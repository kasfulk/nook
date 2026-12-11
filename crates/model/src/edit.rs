//! Grid edit buffer → DML. Pure: the UI records edits, this turns them into statements.

use nook_core::{quote_ident, quote_qualified, Dialect, Error, Result, Value};

use crate::{bind_slot, Bound};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditKind {
    /// A single cell changed in an existing row.
    SetCell,
    /// A new row added in the grid, not yet on the server.
    InsertRow,
    /// An existing row marked for deletion.
    DeleteRow,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RowEdit {
    pub kind: EditKind,
    /// Row index in the grid the edit came from, so the UI can map failures back.
    pub row_index: usize,
    pub schema: Option<String>,
    pub table: String,
    /// Primary key columns and their values. Required for update and delete.
    pub pk: Vec<(String, Value)>,
    /// Columns to write. For `InsertRow` this is the full column list.
    pub changes: Vec<(String, Value)>,
}

/// A write for a driver that speaks commands rather than SQL: one cell set, one row inserted, one
/// row deleted. The shape mirrors `RowEdit` on purpose — `pk` is a list, not one cell, so a
/// composite key (a Redis hash's `key` and `field`) or a typed MongoDB `_id` reaches the driver
/// unencoded, and nothing is matched by its rendered text.
#[derive(Debug, Clone, PartialEq)]
pub enum RowWrite {
    Set {
        schema: Option<String>,
        table: String,
        pk: Vec<(String, Value)>,
        changes: Vec<(String, Value)>,
        /// The changed cells as the grid read them, one per `changes` entry, for a
        /// compare-and-swap: a driver that finds the server's value differs refuses the write.
        old: Vec<(String, Value)>,
    },
    Insert {
        schema: Option<String>,
        table: String,
        row: Vec<(String, Value)>,
    },
    Delete {
        schema: Option<String>,
        table: String,
        pk: Vec<(String, Value)>,
    },
}

impl RowWrite {
    /// The table this write lands in, as the driver named it.
    pub fn table(&self) -> &str {
        match self {
            RowWrite::Set { table, .. }
            | RowWrite::Insert { table, .. }
            | RowWrite::Delete { table, .. } => table,
        }
    }

    /// The key a refusal names: the primary-key cells, rendered, joined the way a human reads them.
    pub fn key_label(&self) -> String {
        let pk = match self {
            RowWrite::Set { pk, .. } | RowWrite::Delete { pk, .. } => pk,
            RowWrite::Insert { row, .. } => row,
        };
        pk.iter()
            .map(|(c, v)| format!("{c}={}", v.display()))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// One `UPDATE` for an existing row, keyed by primary key.
pub fn plan_update(
    schema: Option<&str>,
    table: &str,
    pk: &[(String, Value)],
    changes: &[(String, Value)],
    dialect: Dialect,
) -> Result<String> {
    Ok(format!(
        "{};",
        update_sql(schema, table, pk, changes, dialect, None)?
    ))
}

fn where_from_pk(
    pk: &[(String, Value)],
    dialect: Dialect,
    mut bind: Option<&mut Vec<Value>>,
) -> String {
    pk.iter()
        .map(|(c, v)| {
            if v.is_null() {
                format!("{} IS NULL", quote_ident(c, dialect))
            } else {
                format!(
                    "{} = {}",
                    quote_ident(c, dialect),
                    bind_slot(bind.as_deref_mut(), dialect, v)
                )
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn update_sql(
    schema: Option<&str>,
    table: &str,
    pk: &[(String, Value)],
    changes: &[(String, Value)],
    dialect: Dialect,
    mut bind: Option<&mut Vec<Value>>,
) -> Result<String> {
    if pk.is_empty() {
        return Err(Error::unsupported(format!(
            "{table} has no primary key, so Nook will not guess which row to change"
        )));
    }
    if changes.is_empty() {
        return Err(Error::internal("nothing to update"));
    }
    let sets = changes
        .iter()
        .map(|(c, v)| {
            format!(
                "{} = {}",
                quote_ident(c, dialect),
                bind_slot(bind.as_deref_mut(), dialect, v)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let where_clause = where_from_pk(pk, dialect, bind);
    Ok(format!(
        "UPDATE {} SET {sets} WHERE {where_clause}",
        quote_qualified(schema, table, dialect)
    ))
}

fn insert_sql(
    schema: Option<&str>,
    table: &str,
    changes: &[(String, Value)],
    dialect: Dialect,
    mut bind: Option<&mut Vec<Value>>,
) -> Result<String> {
    if changes.is_empty() {
        return Err(Error::internal("insert with no columns"));
    }
    let cols = changes
        .iter()
        .map(|(c, _)| quote_ident(c, dialect))
        .collect::<Vec<_>>()
        .join(", ");
    let vals = changes
        .iter()
        .map(|(_, v)| bind_slot(bind.as_deref_mut(), dialect, v))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(format!(
        "INSERT INTO {} ({cols}) VALUES ({vals})",
        quote_qualified(schema, table, dialect)
    ))
}

/// An `INSERT` whose values travel beside the statement instead of inside it. `Bound.sql` carries
/// the dialect's placeholders and no trailing semicolon.
pub fn insert_bound(
    schema: Option<&str>,
    table: &str,
    columns: &[String],
    values: &[Value],
    dialect: Dialect,
) -> Result<Bound> {
    let changes: Vec<(String, Value)> = columns
        .iter()
        .cloned()
        .zip(values.iter().cloned())
        .collect();
    let mut bound = Vec::with_capacity(changes.len());
    // An insert with no columns is a caller bug: `insert_sql` refuses it, and turning that into
    // an empty statement here would send nothing and call it applied.
    let sql = insert_sql(schema, table, &changes, dialect, Some(&mut bound))?;
    Ok(Bound { sql, values: bound })
}

fn delete_sql(
    schema: Option<&str>,
    table: &str,
    pk: &[(String, Value)],
    dialect: Dialect,
    bind: Option<&mut Vec<Value>>,
) -> Result<String> {
    if pk.is_empty() {
        return Err(Error::unsupported(format!(
            "{table} has no primary key, so Nook will not guess which row to delete"
        )));
    }
    Ok(format!(
        "DELETE FROM {} WHERE {}",
        quote_qualified(schema, table, dialect),
        where_from_pk(pk, dialect, bind)
    ))
}

/// Statements for a batch of grid edits, in the order the user made them.
pub fn plan(edits: &[RowEdit], dialect: Dialect) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(edits.len());
    for e in edits {
        let sql = match e.kind {
            EditKind::SetCell => {
                format!(
                    "{};",
                    update_sql(
                        e.schema.as_deref(),
                        &e.table,
                        &e.pk,
                        &e.changes,
                        dialect,
                        None
                    )?
                )
            }
            EditKind::InsertRow => format!(
                "{};",
                insert_sql(e.schema.as_deref(), &e.table, &e.changes, dialect, None)?
            ),
            EditKind::DeleteRow => format!(
                "{};",
                delete_sql(e.schema.as_deref(), &e.table, &e.pk, dialect, None)?
            ),
        };
        out.push(sql);
    }
    Ok(out)
}

/// The same statements as `plan`, with the values bound by the server rather than rendered into
/// the text. `sql` carries placeholders and no trailing semicolon.
pub fn plan_bound(edits: &[RowEdit], dialect: Dialect) -> Result<Vec<Bound>> {
    let mut out = Vec::with_capacity(edits.len());
    for e in edits {
        let mut values = Vec::new();
        let sql = match e.kind {
            EditKind::SetCell => update_sql(
                e.schema.as_deref(),
                &e.table,
                &e.pk,
                &e.changes,
                dialect,
                Some(&mut values),
            )?,
            EditKind::InsertRow => insert_sql(
                e.schema.as_deref(),
                &e.table,
                &e.changes,
                dialect,
                Some(&mut values),
            )?,
            EditKind::DeleteRow => delete_sql(
                e.schema.as_deref(),
                &e.table,
                &e.pk,
                dialect,
                Some(&mut values),
            )?,
        };
        out.push(Bound { sql, values });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_uses_primary_key() {
        let sql = plan_update(
            Some("public"),
            "users",
            &[("id".into(), Value::Int(7))],
            &[("email".into(), Value::text("a@b.c"))],
            Dialect::Postgres,
        )
        .expect("planned");
        assert_eq!(
            sql,
            "UPDATE \"public\".\"users\" SET \"email\" = 'a@b.c' WHERE \"id\" = 7;"
        );
    }

    #[test]
    fn update_refuses_without_primary_key() {
        let e = plan_update(
            None,
            "t",
            &[],
            &[("a".into(), Value::Int(1))],
            Dialect::MySql,
        );
        assert!(e.is_err());
    }

    #[test]
    fn null_keys_use_is_null() {
        let sql = plan_update(
            None,
            "t",
            &[("k".into(), Value::Null)],
            &[("v".into(), Value::Int(1))],
            Dialect::Sqlite,
        )
        .expect("planned");
        assert!(sql.contains("WHERE \"k\" IS NULL"));
    }

    #[test]
    fn batch_keeps_order_and_kinds() {
        let edits = vec![
            RowEdit {
                kind: EditKind::InsertRow,
                row_index: 0,
                schema: None,
                table: "t".into(),
                pk: vec![],
                changes: vec![("a".into(), Value::Int(1))],
            },
            RowEdit {
                kind: EditKind::DeleteRow,
                row_index: 3,
                schema: None,
                table: "t".into(),
                pk: vec![("id".into(), Value::Int(9))],
                changes: vec![],
            },
        ];
        let sql = plan(&edits, Dialect::Sqlite).expect("planned");
        assert_eq!(sql.len(), 2);
        assert!(sql[0].starts_with("INSERT INTO \"t\""));
        assert!(sql[1].starts_with("DELETE FROM \"t\" WHERE \"id\" = 9"));
    }

    #[test]
    fn injection_through_a_cell_is_escaped() {
        let sql = plan_update(
            None,
            "t",
            &[("id".into(), Value::Int(1))],
            &[("v".into(), Value::text("x'; DROP TABLE t; --"))],
            Dialect::Postgres,
        )
        .expect("planned");
        assert!(sql.contains("'x''; DROP TABLE t; --'"));
        assert_eq!(sql.matches("DROP TABLE").count(), 1);
    }

    #[test]
    fn bound_update_keeps_values_out_of_the_sql() {
        let edits = vec![RowEdit {
            kind: EditKind::SetCell,
            row_index: 0,
            schema: Some("public".into()),
            table: "users".into(),
            pk: vec![("id".into(), Value::Int(7))],
            changes: vec![("email".into(), Value::text("a@b.c"))],
        }];
        let b = plan_bound(&edits, Dialect::Postgres).expect("planned");
        assert_eq!(b.len(), 1);
        assert_eq!(
            b[0].sql,
            "UPDATE \"public\".\"users\" SET \"email\" = $1 WHERE \"id\" = $2"
        );
        assert_eq!(b[0].values, vec![Value::text("a@b.c"), Value::Int(7)]);
    }

    #[test]
    fn bound_null_key_stays_out_of_the_values() {
        let edits = vec![RowEdit {
            kind: EditKind::DeleteRow,
            row_index: 0,
            schema: None,
            table: "t".into(),
            pk: vec![("k".into(), Value::Null)],
            changes: vec![],
        }];
        let b = plan_bound(&edits, Dialect::Sqlite).expect("planned");
        assert_eq!(b[0].sql, "DELETE FROM \"t\" WHERE \"k\" IS NULL");
        assert!(b[0].values.is_empty());
    }

    #[test]
    fn bound_slots_and_values_share_one_order() {
        let edits = vec![RowEdit {
            kind: EditKind::InsertRow,
            row_index: 0,
            schema: None,
            table: "t".into(),
            pk: vec![],
            changes: vec![
                ("a".into(), Value::Int(1)),
                ("b".into(), Value::Bool(true)),
                ("c".into(), Value::Bytes(vec![0x00, 0x27])),
            ],
        }];
        let b = plan_bound(&edits, Dialect::MySql).expect("planned");
        assert_eq!(b[0].sql, "INSERT INTO `t` (`a`, `b`, `c`) VALUES (?, ?, ?)");
        assert_eq!(b[0].sql.matches('?').count(), 3);
        assert_eq!(b[0].values.len(), 3);
        assert_eq!(b[0].values[2], Value::Bytes(vec![0x00, 0x27]));
    }
}
