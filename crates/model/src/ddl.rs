//! DDL for every dialect: the table designer, the structure diff and the dump all call these.

use nook_core::{quote_ident, quote_qualified, sql_literal, Dialect, Error, Result, Value};

use crate::{bind_slot, Bound};

use crate::{Column, ForeignKey, Index, Table};

/// Column definition as it appears inside `CREATE TABLE`.
/// `inline_pk` is true when this is the table's single primary key column; composite keys become a table constraint instead.
pub fn column_ddl(col: &Column, dialect: Dialect, inline_pk: bool) -> String {
    let mut ty = col.type_name.trim().to_string();
    if ty.is_empty() {
        // T-SQL has no TEXT type; nvarchar(max) is its unbounded string.
        ty = match dialect {
            Dialect::SqlServer => "nvarchar(max)".into(),
            _ => "TEXT".into(),
        };
    }
    if col.auto_increment {
        match dialect {
            Dialect::Sqlite => {
                // SQLite only auto-assigns when the declared type is exactly INTEGER.
                if !ty.eq_ignore_ascii_case("integer") {
                    ty = "INTEGER".into();
                }
            }
            Dialect::Postgres => {
                let upper = ty.to_ascii_uppercase();
                if !upper.contains("SERIAL") && !upper.contains("IDENTITY") {
                    ty = if upper.contains("BIG") {
                        "bigserial".into()
                    } else if upper.contains("SMALL") {
                        "smallserial".into()
                    } else {
                        "serial".into()
                    };
                }
            }
            Dialect::SqlServer => {
                // IDENTITY attaches only to an integer column, and T-SQL wants NOT NULL before
                // the key clause; the arm carries both so the inline primary key stays valid.
                let int = ty.to_ascii_lowercase();
                if !matches!(int.as_str(), "int" | "bigint" | "smallint" | "tinyint") {
                    ty = "int".into();
                }
                ty.push_str(" IDENTITY(1,1)");
                if !col.nullable && inline_pk {
                    ty.push_str(" NOT NULL");
                }
            }
            Dialect::MySql => {}
        }
    }
    let mut out = quote_ident(&col.name, dialect);
    out.push(' ');
    out.push_str(&ty);
    if inline_pk {
        out.push_str(" PRIMARY KEY");
        if col.auto_increment {
            match dialect {
                Dialect::Sqlite => out.push_str(" AUTOINCREMENT"),
                Dialect::MySql => out.push_str(" AUTO_INCREMENT"),
                // T-SQL: IDENTITY already sits on the column type above.
                Dialect::SqlServer | Dialect::Postgres => {}
            }
        }
    } else if col.auto_increment && dialect == Dialect::MySql {
        out.push_str(" AUTO_INCREMENT");
    }
    // SQLite and SQL Server take NOT NULL outside the key clause for an inline key (T-SQL's
    // identity arm already emitted it), so the key column does not get a second one here.
    if !(col.nullable || inline_pk && matches!(dialect, Dialect::Sqlite | Dialect::SqlServer)) {
        out.push_str(" NOT NULL");
    }
    if let Some(d) = &col.default {
        if !d.is_empty() {
            out.push_str(" DEFAULT ");
            out.push_str(d);
        }
    }
    out
}

/// `CREATE TABLE`, primary key inlined. Indexes and foreign keys come from the sibling helpers —
/// except when `inline_foreign_keys` is set: SQLite cannot `ALTER TABLE … ADD FOREIGN KEY`, so a
/// rebuild has to carry the constraints inside the CREATE it runs.
pub fn create_table(table: &Table, dialect: Dialect) -> String {
    create_table_with(table, dialect, false)
}

pub fn create_table_with(table: &Table, dialect: Dialect, inline_foreign_keys: bool) -> String {
    let target = quote_qualified(table.schema.as_deref(), &table.name, dialect);
    let pk = table.primary_key();
    let inline = pk.len() == 1;
    let mut defs: Vec<String> = table
        .columns
        .iter()
        .map(|c| column_ddl(c, dialect, inline && c.primary_key))
        .collect();
    if pk.len() > 1 {
        defs.push(format!(
            "PRIMARY KEY ({})",
            pk.iter()
                .map(|c| quote_ident(c, dialect))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if inline_foreign_keys {
        for fk in &table.foreign_keys {
            let cols = fk
                .columns
                .iter()
                .map(|c| quote_ident(c, dialect))
                .collect::<Vec<_>>()
                .join(", ");
            let ref_target = quote_qualified(
                fk.ref_schema.as_deref().or(table.schema.as_deref()),
                &fk.ref_table,
                dialect,
            );
            let ref_cols = fk
                .ref_columns
                .iter()
                .map(|c| quote_ident(c, dialect))
                .collect::<Vec<_>>()
                .join(", ");
            let mut constraint =
                format!("FOREIGN KEY ({cols}) REFERENCES {ref_target} ({ref_cols})",);
            if !fk.on_delete.is_empty() && !fk.on_delete.eq_ignore_ascii_case("no action") {
                constraint.push_str(&format!(" ON DELETE {}", fk.on_delete.to_ascii_uppercase()));
            }
            if !fk.on_update.is_empty() && !fk.on_update.eq_ignore_ascii_case("no action") {
                constraint.push_str(&format!(" ON UPDATE {}", fk.on_update.to_ascii_uppercase()));
            }
            defs.push(constraint);
        }
    }
    format!("CREATE TABLE {target} (\n  {}\n);", defs.join(",\n  "))
}

pub fn create_indexes(table: &Table, dialect: Dialect) -> Vec<String> {
    table
        .indexes
        .iter()
        .filter(|i| !i.primary)
        .map(|i| create_index(table.schema.as_deref(), &table.name, i, dialect))
        .collect()
}

pub fn create_index(schema: Option<&str>, table: &str, index: &Index, dialect: Dialect) -> String {
    let cols = index
        .columns
        .iter()
        .map(|c| quote_ident(c, dialect))
        .collect::<Vec<_>>()
        .join(", ");
    let unique = if index.unique { "UNIQUE " } else { "" };
    let target = quote_qualified(schema, table, dialect);
    format!(
        "CREATE {unique}INDEX {} ON {target} ({cols});",
        quote_ident(&index.name, dialect)
    )
}

pub fn create_foreign_keys(table: &Table, dialect: Dialect) -> Vec<String> {
    table
        .foreign_keys
        .iter()
        .map(|fk| add_foreign_key(table.schema.as_deref(), &table.name, fk, dialect))
        .collect()
}

pub fn add_foreign_key(
    schema: Option<&str>,
    table: &str,
    fk: &ForeignKey,
    dialect: Dialect,
) -> String {
    let target = quote_qualified(schema, table, dialect);
    let cols = fk
        .columns
        .iter()
        .map(|c| quote_ident(c, dialect))
        .collect::<Vec<_>>()
        .join(", ");
    let ref_target = quote_qualified(fk.ref_schema.as_deref().or(schema), &fk.ref_table, dialect);
    let ref_cols = fk
        .ref_columns
        .iter()
        .map(|c| quote_ident(c, dialect))
        .collect::<Vec<_>>()
        .join(", ");
    let mut sql = format!(
        "ALTER TABLE {target} ADD CONSTRAINT {} FOREIGN KEY ({cols}) REFERENCES {ref_target} ({ref_cols})",
        quote_ident(&fk.name, dialect)
    );
    if !fk.on_delete.is_empty() && !fk.on_delete.eq_ignore_ascii_case("no action") {
        sql.push_str(&format!(" ON DELETE {}", fk.on_delete.to_ascii_uppercase()));
    }
    if !fk.on_update.is_empty() && !fk.on_update.eq_ignore_ascii_case("no action") {
        sql.push_str(&format!(" ON UPDATE {}", fk.on_update.to_ascii_uppercase()));
    }
    sql.push(';');
    sql
}

pub fn drop_table(schema: Option<&str>, table: &str, dialect: Dialect, if_exists: bool) -> String {
    let target = quote_qualified(schema, table, dialect);
    let guard = if if_exists { "IF EXISTS " } else { "" };
    match dialect {
        Dialect::MySql => format!("DROP TABLE {guard}{target};"),
        _ => format!("DROP TABLE {guard}{target};"),
    }
}

pub fn drop_table_cascade(schema: Option<&str>, table: &str, dialect: Dialect) -> String {
    let target = quote_qualified(schema, table, dialect);
    match dialect {
        Dialect::Postgres => format!("DROP TABLE IF EXISTS {target} CASCADE;"),
        // T-SQL has no CASCADE; the server refuses when dependants exist.
        Dialect::MySql | Dialect::Sqlite | Dialect::SqlServer => {
            format!("DROP TABLE IF EXISTS {target};")
        }
    }
}

pub fn truncate_table(schema: Option<&str>, table: &str, dialect: Dialect) -> String {
    let target = quote_qualified(schema, table, dialect);
    match dialect {
        Dialect::Sqlite => format!("DELETE FROM {target};"),
        Dialect::MySql | Dialect::SqlServer => format!("TRUNCATE TABLE {target};"),
        Dialect::Postgres => format!("TRUNCATE TABLE {target} RESTART IDENTITY CASCADE;"),
    }
}

/// An insert that updates instead of colliding, in the dialect's own syntax.
///
/// `columns` is the full insert list, `key` the columns whose uniqueness decides a collision. Every
/// non-key column is overwritten on conflict: an upsert whose point is "make the row match the file"
/// that leaves half the columns stale is a worse lie than a failed insert.
///
/// MySQL has no column list on the update side — it rewrites every column not named in the key —
/// so the two shapes genuinely differ and both are written out rather than approximated.
pub fn upsert_statement(
    schema: Option<&str>,
    table: &str,
    columns: &[String],
    key: &[String],
    values: &[Value],
    dialect: Dialect,
) -> String {
    format!(
        "{};",
        upsert_with(schema, table, columns, key, values, dialect, None)
    )
}

/// The same upsert with the values bound by the server; `sql` carries placeholders and no
/// trailing semicolon.
pub fn upsert_bound(
    schema: Option<&str>,
    table: &str,
    columns: &[String],
    key: &[String],
    values: &[Value],
    dialect: Dialect,
) -> Bound {
    let mut bound = Vec::with_capacity(values.len());
    let sql = upsert_with(
        schema,
        table,
        columns,
        key,
        values,
        dialect,
        Some(&mut bound),
    );
    Bound { sql, values: bound }
}

fn upsert_with(
    schema: Option<&str>,
    table: &str,
    columns: &[String],
    key: &[String],
    values: &[Value],
    dialect: Dialect,
    mut bind: Option<&mut Vec<Value>>,
) -> String {
    let target = quote_qualified(schema, table, dialect);
    let column_list = columns
        .iter()
        .map(|c| quote_ident(c, dialect))
        .collect::<Vec<_>>()
        .join(", ");
    // Every value appears exactly once in the statement — the conflict side reads the inserted row
    // (`excluded.`, `VALUES()`, `src.`), never a second rendering of the same value.
    let literals = values
        .iter()
        .map(|v| bind_slot(bind.as_deref_mut(), dialect, v))
        .collect::<Vec<_>>()
        .join(", ");
    let updating: Vec<&String> = columns
        .iter()
        .filter(|c| !key.iter().any(|k| k == *c))
        .collect();
    let key_list = key
        .iter()
        .map(|c| quote_ident(c, dialect))
        .collect::<Vec<_>>()
        .join(", ");
    match dialect {
        Dialect::Sqlite | Dialect::Postgres => {
            if updating.is_empty() {
                format!(
                    "INSERT INTO {target} ({column_list}) VALUES ({literals}) \
                     ON CONFLICT ({key_list}) DO NOTHING"
                )
            } else {
                let sets = updating
                    .iter()
                    .map(|c| format!("{col} = excluded.{col}", col = quote_ident(c, dialect)))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "INSERT INTO {target} ({column_list}) VALUES ({literals}) \
                     ON CONFLICT ({key_list}) DO UPDATE SET {sets}"
                )
            }
        }
        Dialect::MySql => {
            if updating.is_empty() {
                // A key-only insert has nothing to update; the key column keeps its value.
                let first = key
                    .first()
                    .map(|c| quote_ident(c, dialect))
                    .unwrap_or_else(|| "id".into());
                format!(
                    "INSERT INTO {target} ({column_list}) VALUES ({literals}) \
                     ON DUPLICATE KEY UPDATE {first} = {first}"
                )
            } else {
                let sets = updating
                    .iter()
                    .map(|c| {
                        let col = quote_ident(c, dialect);
                        format!("{col} = VALUES({col})")
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "INSERT INTO {target} ({column_list}) VALUES ({literals}) \
                     ON DUPLICATE KEY UPDATE {sets}"
                )
            }
        }
        Dialect::SqlServer => {
            // MERGE is the single-statement upsert T-SQL has. The source row is a one-row VALUES
            // table named for its columns, so the ON clause can name the key and the INSERT side
            // can read every value back as `src.<col>`.
            let on = key
                .iter()
                .map(|c| {
                    let col = quote_ident(c, dialect);
                    format!("t.{col} = src.{col}")
                })
                .collect::<Vec<_>>()
                .join(" AND ");
            let src_values = columns
                .iter()
                .map(|c| format!("src.{}", quote_ident(c, dialect)))
                .collect::<Vec<_>>()
                .join(", ");
            let matched = if updating.is_empty() {
                String::new()
            } else {
                let sets = updating
                    .iter()
                    .map(|c| {
                        let col = quote_ident(c, dialect);
                        format!("t.{col} = src.{col}")
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("WHEN MATCHED THEN UPDATE SET {sets} ")
            };
            format!(
                "MERGE INTO {target} AS t USING (VALUES ({literals})) AS src ({column_list}) \
                 ON {on} {matched}WHEN NOT MATCHED THEN INSERT ({column_list}) VALUES ({src_values})"
            )
        }
    }
}

pub fn rename_table(schema: Option<&str>, from: &str, to: &str, dialect: Dialect) -> String {
    if dialect == Dialect::SqlServer {
        // T-SQL renames through the sp_rename procedure: the old name is a quoted object path,
        // the new name is bare (no schema, no brackets).
        let target = quote_qualified(schema, from, dialect);
        return format!(
            "EXEC sp_rename {}, {};",
            sql_literal(&Value::Text(target), dialect),
            sql_literal(&Value::Text(to.to_string()), dialect)
        );
    }
    // Postgres and SQLite take a bare target name; MySQL allows a qualified one.
    let (target, dest) = match dialect {
        Dialect::MySql => (
            quote_qualified(schema, from, dialect),
            quote_qualified(schema, to, dialect),
        ),
        _ => (
            quote_qualified(None, from, dialect),
            quote_qualified(None, to, dialect),
        ),
    };
    format!("ALTER TABLE {target} RENAME TO {dest};")
}

pub fn add_column(schema: Option<&str>, table: &str, col: &Column, dialect: Dialect) -> String {
    // T-SQL spells it `ADD <column>`; the COLUMN keyword is not accepted.
    let add = if dialect == Dialect::SqlServer {
        "ADD"
    } else {
        "ADD COLUMN"
    };
    format!(
        "ALTER TABLE {} {add} {};",
        quote_qualified(schema, table, dialect),
        column_ddl(col, dialect, false)
    )
}

pub fn drop_column(schema: Option<&str>, table: &str, column: &str, dialect: Dialect) -> String {
    format!(
        "ALTER TABLE {} DROP COLUMN {};",
        quote_qualified(schema, table, dialect),
        quote_ident(column, dialect)
    )
}

pub fn rename_column(
    schema: Option<&str>,
    table: &str,
    from: &str,
    to: &str,
    dialect: Dialect,
) -> Result<String> {
    let target = quote_qualified(schema, table, dialect);
    Ok(match dialect {
        Dialect::MySql => format!(
            "ALTER TABLE {target} RENAME COLUMN {} TO {};",
            quote_ident(from, dialect),
            quote_ident(to, dialect)
        ),
        Dialect::Postgres => format!(
            "ALTER TABLE {target} RENAME COLUMN {} TO {};",
            quote_ident(from, dialect),
            quote_ident(to, dialect)
        ),
        // T-SQL renames a column with sp_rename: the old path is `schema.table.column`, the new
        // name is bare, and the trailing 'COLUMN' says what kind of object it is.
        Dialect::SqlServer => {
            let old = format!("{}.{}", target, quote_ident(from, dialect));
            format!(
                "EXEC sp_rename {}, {}, 'COLUMN';",
                sql_literal(&Value::Text(old), dialect),
                sql_literal(&Value::Text(to.to_string()), dialect)
            )
        }
        // SQLite has supported RENAME COLUMN since 3.25.
        Dialect::Sqlite => format!(
            "ALTER TABLE {target} RENAME COLUMN {} TO {};",
            quote_ident(from, dialect),
            quote_ident(to, dialect)
        ),
    })
}

pub fn alter_column_type(
    schema: Option<&str>,
    table: &str,
    column: &str,
    new_type: &str,
    dialect: Dialect,
) -> Result<String> {
    let target = quote_qualified(schema, table, dialect);
    match dialect {
        Dialect::Postgres => Ok(format!(
            "ALTER TABLE {target} ALTER COLUMN {} TYPE {new_type} USING {}::{new_type};",
            quote_ident(column, dialect),
            quote_ident(column, dialect)
        )),
        Dialect::MySql => Ok(format!(
            "ALTER TABLE {target} MODIFY COLUMN {} {new_type};",
            quote_ident(column, dialect)
        )),
        Dialect::SqlServer => Ok(format!(
            "ALTER TABLE {target} ALTER COLUMN {} {new_type};",
            quote_ident(column, dialect)
        )),
        Dialect::Sqlite => Err(Error::unsupported(
            "SQLite cannot change a column type in place; rebuild the table (Create new table, copy, drop, rename)",
        )),
    }
}

pub fn set_nullable(
    schema: Option<&str>,
    table: &str,
    column: &str,
    nullable: bool,
    type_name: &str,
    dialect: Dialect,
) -> Result<String> {
    let target = quote_qualified(schema, table, dialect);
    let clause = if nullable {
        "DROP NOT NULL"
    } else {
        "SET NOT NULL"
    };
    match dialect {
        Dialect::Postgres => Ok(format!(
            "ALTER TABLE {target} ALTER COLUMN {} {clause};",
            quote_ident(column, dialect)
        )),
        Dialect::MySql => Ok(format!(
            "ALTER TABLE {target} MODIFY COLUMN {} {type_name}{};",
            quote_ident(column, dialect),
            if nullable { " NULL" } else { " NOT NULL" }
        )),
        // T-SQL restates the type and the nullability in one ALTER COLUMN.
        Dialect::SqlServer => Ok(format!(
            "ALTER TABLE {target} ALTER COLUMN {} {type_name} {};",
            quote_ident(column, dialect),
            if nullable { "NULL" } else { "NOT NULL" }
        )),
        Dialect::Sqlite => Err(Error::unsupported(
            "SQLite cannot change NOT NULL in place; rebuild the table",
        )),
    }
}

pub fn set_default(
    schema: Option<&str>,
    table: &str,
    column: &str,
    default: Option<&str>,
    dialect: Dialect,
) -> Result<String> {
    let target = quote_qualified(schema, table, dialect);
    let value = default.unwrap_or("");
    Ok(match dialect {
        Dialect::Postgres => format!(
            "ALTER TABLE {target} ALTER COLUMN {} {};",
            quote_ident(column, dialect),
            if value.is_empty() {
                "DROP DEFAULT".to_string()
            } else {
                format!("SET DEFAULT {value}")
            }
        ),
        Dialect::SqlServer => {
            return Err(Error::unsupported(
                "T-SQL defaults are named constraints; drop and recreate the constraint instead",
            ))
        }
        Dialect::MySql | Dialect::Sqlite => {
            return Err(Error::unsupported(format!(
                "{} cannot change a default in place{}",
                dialect_label(dialect),
                if dialect == Dialect::Sqlite {
                    "; rebuild the table"
                } else {
                    ""
                }
            )))
        }
    })
}

/// Give a keyless table its primary key. SQLite cannot ALTER a key in place — it needs the full
/// table rebuild, which the designer does not drive yet — so it refuses with the reason.
pub fn add_primary_key(
    schema: Option<&str>,
    table: &str,
    columns: &[String],
    dialect: Dialect,
) -> Result<String> {
    match dialect {
        Dialect::Sqlite => Err(Error::unsupported(
            "SQLite cannot add a primary key in place; rebuild the table with the columns marked as keys",
        )),
        _ => {
            let cols = columns
                .iter()
                .map(|c| quote_ident(c, dialect))
                .collect::<Vec<_>>()
                .join(", ");
            Ok(format!(
                "ALTER TABLE {} ADD PRIMARY KEY ({});",
                quote_qualified(schema, table, dialect),
                cols
            ))
        }
    }
}

pub fn drop_index(schema: Option<&str>, table: &str, index: &str, dialect: Dialect) -> String {
    match dialect {
        Dialect::MySql | Dialect::SqlServer => format!(
            "DROP INDEX {} ON {};",
            quote_ident(index, dialect),
            quote_qualified(schema, table, dialect)
        ),
        _ => format!("DROP INDEX IF EXISTS {};", quote_ident(index, dialect)),
    }
}

pub fn dialect_label(d: Dialect) -> &'static str {
    match d {
        Dialect::Sqlite => "SQLite",
        Dialect::Postgres => "PostgreSQL",
        Dialect::MySql => "MySQL",
        Dialect::SqlServer => "SQL Server",
    }
}

/// `CREATE TRIGGER` for the three dialects. The body is the server-side language as-is
/// (`BEGIN … END` / `EXECUTE FUNCTION …`); we wire the header, the caller owns the body.
pub fn create_trigger(
    schema: Option<&str>,
    name: &str,
    table: &str,
    timing: &str,
    events: &str,
    body: &str,
    dialect: Dialect,
) -> String {
    let quoted = quote_ident(name, dialect);
    let target = quote_qualified(schema, table, dialect);
    match dialect {
        // SQLite has no schemas in the PostgreSQL sense: the table alone is right.
        Dialect::Sqlite => format!(
            "CREATE TRIGGER {quoted} {timing} {events} ON {target}\nBEGIN\n{body}\nEND;"
        ),
        Dialect::Postgres => format!(
            "CREATE TRIGGER {quoted} {timing} {events} ON {target} FOR EACH ROW EXECUTE FUNCTION {body};"
        ),
        Dialect::MySql => format!(
            "CREATE TRIGGER {quoted} {timing} {events} ON {target} FOR EACH ROW\nBEGIN\n{body}\nEND;"
        ),
        // T-SQL has no FOR EACH ROW and no BEFORE timing: AFTER or INSTEAD OF, body behind AS.
        // The trigger name is schema-qualified: a bare name lands in the caller's default schema.
        Dialect::SqlServer => format!(
            "CREATE TRIGGER {} ON {target} {timing} {events}\nAS\nBEGIN\n{body}\nEND;",
            quote_qualified(schema, name, dialect)
        ),
    }
}

/// PG requires an unqualified trigger name plus the trigger's table in
/// `DROP TRIGGER … ON table`; SQLite and MySQL reject `ON`, so it is only
/// interpolated for Postgres.
pub fn drop_trigger(schema: Option<&str>, name: &str, table: &str, dialect: Dialect) -> String {
    let target = quote_ident(name, dialect);
    match dialect {
        // SQLite has no IF EXISTS for triggers.
        Dialect::Sqlite => format!("DROP TRIGGER {target};"),
        Dialect::Postgres => {
            format!(
                "DROP TRIGGER IF EXISTS {target} ON {};",
                quote_qualified(schema, table, dialect)
            )
        }
        // T-SQL drops the schema-qualified trigger name, not the bare helper's.
        Dialect::SqlServer => format!(
            "DROP TRIGGER IF EXISTS {};",
            quote_qualified(schema, name, dialect)
        ),
        Dialect::MySql => format!("DROP TRIGGER IF EXISTS {target};"),
    }
}

/// `CREATE FUNCTION`/`CREATE PROCEDURE`: the body is passed through verbatim — the dialects'
/// function languages are too different to generate, so we only enforce the create-or-replace
/// header per dialect.
pub fn create_routine(
    schema: Option<&str>,
    name: &str,
    kind: &str,
    body: &str,
    dialect: Dialect,
) -> String {
    let target = quote_qualified(schema, name, dialect);
    match (dialect, kind) {
        (Dialect::Postgres, "function") => {
            format!("CREATE OR REPLACE FUNCTION {target} {body}")
        }
        (Dialect::Postgres, _) => format!("CREATE OR REPLACE PROCEDURE {target} {body}"),
        (Dialect::MySql, "function") => format!("CREATE FUNCTION {target} {body}"),
        (Dialect::MySql, _) => format!("CREATE PROCEDURE {target} {body}"),
        (Dialect::SqlServer, "function") => format!("CREATE OR ALTER FUNCTION {target} {body}"),
        (Dialect::SqlServer, _) => format!("CREATE OR ALTER PROCEDURE {target} {body}"),
        // SQLite has no stored functions: routes go through `create_function` at connection
        // time, not DDL, so this arm only exists to keep the match total.
        (Dialect::Sqlite, _) => format!("CREATE TRIGGER {target} {body}"),
    }
}

pub fn drop_routine(schema: Option<&str>, name: &str, kind: &str, dialect: Dialect) -> String {
    let target = quote_qualified(schema, name, dialect);
    let kw = if kind == "function" {
        "FUNCTION"
    } else {
        "PROCEDURE"
    };
    match dialect {
        Dialect::Sqlite => format!("DROP {kw} {target};"),
        _ => format!("DROP {kw} IF EXISTS {target};"),
    }
}

pub fn create_sequence(seq: &crate::Sequence, dialect: Dialect) -> String {
    let target = quote_qualified(seq.schema.as_deref(), &seq.name, dialect);
    let mut s = format!("CREATE SEQUENCE {target}");
    if seq.start != 0 {
        s.push_str(&format!(" START WITH {}", seq.start));
    }
    if seq.increment != 1 {
        s.push_str(&format!(" INCREMENT BY {}", seq.increment));
    }
    if let Some(min) = seq.min {
        s.push_str(&format!(" MINVALUE {min}"));
    }
    if let Some(max) = seq.max {
        s.push_str(&format!(" MAXVALUE {max}"));
    }
    if seq.cycle {
        s.push_str(" CYCLE");
    }
    s.push(';');
    s
}

pub fn drop_sequence(schema: Option<&str>, name: &str, dialect: Dialect) -> String {
    format!(
        "DROP SEQUENCE IF EXISTS {};",
        quote_qualified(schema, name, dialect)
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    fn users() -> Table {
        let mut t = Table::new(Some("public".into()), "users");
        let mut id = Column::new("id", "int8");
        id.primary_key = true;
        id.nullable = false;
        t.columns.push(id);
        let mut email = Column::new("email", "text");
        email.nullable = false;
        t.columns.push(email);
        t.columns.push(Column::new("note", "text"));
        t
    }

    #[test]
    fn create_table_per_dialect() {
        let t = users();
        let pg = create_table(&t, Dialect::Postgres);
        assert!(pg.starts_with("CREATE TABLE \"public\".\"users\" ("));
        assert!(pg.contains("\"id\" int8 PRIMARY KEY"));
        let my = create_table(&t, Dialect::MySql);
        assert!(my.starts_with("CREATE TABLE `public`.`users` ("));
    }

    #[test]
    fn autoincrement_maps_to_serial_and_autoincrement() {
        let mut t = Table::new(None, "t");
        let mut id = Column::new("id", "bigint");
        id.primary_key = true;
        id.auto_increment = true;
        t.columns.push(id);
        assert!(create_table(&t, Dialect::Postgres).contains("\"id\" bigserial"));
        assert!(create_table(&t, Dialect::MySql).contains("AUTO_INCREMENT"));
        assert!(create_table(&t, Dialect::Sqlite).contains("INTEGER PRIMARY KEY AUTOINCREMENT"));
    }

    #[test]
    fn tsql_ddl_shapes() {
        let mut t = Table::new(Some("dbo".into()), "users");
        let mut id = Column::new("id", "int");
        id.primary_key = true;
        id.nullable = false;
        id.auto_increment = true;
        t.columns.push(id);
        t.columns.push(Column::new("email", "nvarchar(120)"));
        let create = create_table(&t, Dialect::SqlServer);
        assert!(
            create.starts_with("CREATE TABLE [dbo].[users] ("),
            "{create}"
        );
        assert!(
            create.contains("[id] int IDENTITY(1,1) NOT NULL PRIMARY KEY"),
            "{create}"
        );

        assert_eq!(
            truncate_table(Some("dbo"), "users", Dialect::SqlServer),
            "TRUNCATE TABLE [dbo].[users];"
        );
        assert_eq!(
            rename_table(Some("dbo"), "users", "people", Dialect::SqlServer),
            "EXEC sp_rename N'[dbo].[users]', N'people';"
        );
        assert_eq!(
            rename_column(Some("dbo"), "users", "email", "mail", Dialect::SqlServer).expect("tsql"),
            "EXEC sp_rename N'[dbo].[users].[email]', N'mail', 'COLUMN';"
        );
        assert_eq!(
            drop_index(Some("dbo"), "users", "ix_email", Dialect::SqlServer),
            "DROP INDEX [ix_email] ON [dbo].[users];"
        );
        assert_eq!(
            add_column(
                Some("dbo"),
                "users",
                &Column::new("note", "nvarchar(max)"),
                Dialect::SqlServer
            ),
            "ALTER TABLE [dbo].[users] ADD [note] nvarchar(max);"
        );
        assert!(set_nullable(
            Some("dbo"),
            "users",
            "email",
            true,
            "nvarchar(120)",
            Dialect::SqlServer
        )
        .expect("tsql")
        .contains("ALTER COLUMN [email] nvarchar(120) NULL;"));
        assert!(set_default(
            Some("dbo"),
            "users",
            "email",
            Some("''"),
            Dialect::SqlServer
        )
        .is_err());

        let merge = upsert_statement(
            Some("dbo"),
            "users",
            &["id".into(), "email".into()],
            &["id".into()],
            &[Value::Int(1), Value::Text("a@b".into())],
            Dialect::SqlServer,
        );
        assert!(
            merge.starts_with(
                "MERGE INTO [dbo].[users] AS t USING (VALUES (1, N'a@b')) AS src ([id], [email])"
            ),
            "{merge}"
        );
        assert!(merge.contains("ON t.[id] = src.[id]"), "{merge}");
        assert!(
            merge.contains("WHEN MATCHED THEN UPDATE SET t.[email] = src.[email]"),
            "{merge}"
        );
        assert!(
            merge.contains(
                "WHEN NOT MATCHED THEN INSERT ([id], [email]) VALUES (src.[id], src.[email]);"
            ),
            "{merge}"
        );

        assert_eq!(
            create_trigger(
                Some("dbo"),
                "touch",
                "users",
                "AFTER",
                "UPDATE",
                "UPDATE users SET touched = 1;",
                Dialect::SqlServer,
            ),
            "CREATE TRIGGER [dbo].[touch] ON [dbo].[users] AFTER UPDATE\nAS\nBEGIN\nUPDATE users SET touched = 1;\nEND;"
        );
        assert_eq!(
            drop_trigger(Some("dbo"), "touch", "users", Dialect::SqlServer),
            "DROP TRIGGER IF EXISTS [dbo].[touch];"
        );
        assert_eq!(dialect_label(Dialect::SqlServer), "SQL Server");
    }

    #[test]
    fn composite_primary_key_is_a_table_constraint() {
        let mut t = Table::new(None, "m");
        let mut a = Column::new("a", "int");
        a.primary_key = true;
        let mut b = Column::new("b", "int");
        b.primary_key = true;
        t.columns.push(a);
        t.columns.push(b);
        assert!(create_table(&t, Dialect::Postgres).contains("PRIMARY KEY (\"a\", \"b\")"));
    }

    #[test]
    fn add_primary_key_per_dialect() {
        assert_eq!(
            add_primary_key(None, "users", &["id".into()], Dialect::Postgres).expect("pg"),
            "ALTER TABLE \"users\" ADD PRIMARY KEY (\"id\");"
        );
        assert_eq!(
            add_primary_key(Some("public"), "users", &["id".into()], Dialect::MySql)
                .expect("mysql"),
            "ALTER TABLE `public`.`users` ADD PRIMARY KEY (`id`);"
        );
        assert_eq!(
            add_primary_key(None, "m", &["a".into(), "b".into()], Dialect::Postgres).expect("pg"),
            "ALTER TABLE \"m\" ADD PRIMARY KEY (\"a\", \"b\");"
        );
        let err = add_primary_key(None, "t", &["id".into()], Dialect::Sqlite)
            .expect_err("sqlite cannot alter a key in place");
        assert!(err.to_string().contains("rebuild"));
    }

    #[test]
    fn truncate_and_indexes_follow_the_dialect() {
        assert_eq!(
            truncate_table(None, "t", Dialect::Sqlite),
            "DELETE FROM \"t\";"
        );
        assert_eq!(
            truncate_table(Some("s"), "t", Dialect::MySql),
            "TRUNCATE TABLE `s`.`t`;"
        );
        let idx = Index {
            name: "ix_email".into(),
            columns: vec!["email".into()],
            unique: true,
            ..Index::default()
        };
        assert_eq!(
            create_index(Some("public"), "users", &idx, Dialect::Postgres),
            "CREATE UNIQUE INDEX \"ix_email\" ON \"public\".\"users\" (\"email\");"
        );
        assert_eq!(
            drop_index(Some("s"), "t", "ix", Dialect::MySql),
            "DROP INDEX `ix` ON `s`.`t`;"
        );
    }

    #[test]
    fn unsupported_in_place_changes_say_so() {
        assert!(alter_column_type(None, "t", "c", "bigint", Dialect::Sqlite).is_err());
        assert!(set_nullable(None, "t", "c", false, "int", Dialect::Sqlite).is_err());
        assert!(alter_column_type(None, "t", "c", "bigint", Dialect::Postgres).is_ok());
    }

    #[test]
    fn foreign_key_with_actions() {
        let fk = ForeignKey {
            name: "fk_a".into(),
            columns: vec!["author_id".into()],
            ref_schema: Some("public".into()),
            ref_table: "users".into(),
            ref_columns: vec!["id".into()],
            on_delete: "cascade".into(),
            on_update: String::new(),
        };
        let sql = add_foreign_key(Some("public"), "posts", &fk, Dialect::Postgres);
        assert!(sql.contains("FOREIGN KEY (\"author_id\") REFERENCES \"public\".\"users\" (\"id\") ON DELETE CASCADE"));
    }

    #[test]
    fn trigger_routine_sequence_ddl_per_dialect() {
        let sql = create_trigger(
            Some("public"),
            "touch",
            "users",
            "BEFORE",
            "UPDATE",
            "UPDATE users SET touched = 1;",
            Dialect::Sqlite,
        );
        assert_eq!(
            sql,
            "CREATE TRIGGER \"touch\" BEFORE UPDATE ON \"users\"\nBEGIN\nUPDATE users SET touched = 1;\nEND;"
        );
        let sql = create_trigger(
            Some("public"),
            "touch",
            "users",
            "AFTER",
            "INSERT",
            "notify_inserted()",
            Dialect::Postgres,
        );
        assert_eq!(
            sql,
            "CREATE TRIGGER \"touch\" AFTER INSERT ON \"public\".\"users\" FOR EACH ROW EXECUTE FUNCTION notify_inserted();"
        );
        assert_eq!(
            drop_trigger(None, "touch", "users", Dialect::Sqlite),
            "DROP TRIGGER \"touch\";"
        );
        assert_eq!(
            drop_trigger(Some("public"), "touch", "users", Dialect::Postgres),
            "DROP TRIGGER IF EXISTS \"touch\" ON \"public\".\"users\";"
        );

        let sql = create_routine(
            Some("public"),
            "add",
            "function",
            "(a int, b int) RETURNS int AS $$ SELECT a + b $$ LANGUAGE SQL;",
            Dialect::Postgres,
        );
        assert!(sql.starts_with("CREATE OR REPLACE FUNCTION \"public\".\"add\""));
        assert!(sql.ends_with("LANGUAGE SQL;"));
        assert_eq!(
            drop_routine(Some("public"), "add", "function", Dialect::Postgres),
            "DROP FUNCTION IF EXISTS \"public\".\"add\";"
        );
        assert_eq!(
            drop_routine(None, "add", "procedure", Dialect::MySql),
            "DROP PROCEDURE IF EXISTS `add`;"
        );

        let seq = crate::Sequence {
            schema: Some("public".into()),
            name: "order_seq".into(),
            start: 10,
            increment: 5,
            min: Some(10),
            max: Some(1000),
            cycle: true,
            ..Default::default()
        };
        assert_eq!(
            create_sequence(&seq, Dialect::Postgres),
            "CREATE SEQUENCE \"public\".\"order_seq\" START WITH 10 INCREMENT BY 5 MINVALUE 10 MAXVALUE 1000 CYCLE;"
        );
        // Defaults stay silent: increment 1 and no bounds emit a bare create.
        let plain = crate::Sequence {
            name: "s".into(),
            ..Default::default()
        };
        assert_eq!(
            create_sequence(&plain, Dialect::Postgres),
            "CREATE SEQUENCE \"s\";"
        );
        assert_eq!(
            drop_sequence(Some("public"), "s", Dialect::Postgres),
            "DROP SEQUENCE IF EXISTS \"public\".\"s\";"
        );
    }

    #[test]
    fn upsert_bound_keeps_one_slot_per_column() {
        let columns = vec!["id".to_string(), "email".to_string()];
        let key = vec!["id".to_string()];
        let values = vec![Value::Int(1), Value::text("o'x")];
        let pg = upsert_bound(
            Some("public"),
            "u",
            &columns,
            &key,
            &values,
            Dialect::Postgres,
        );
        assert!(pg.sql.contains("VALUES ($1, $2)"), "{}", pg.sql);
        assert!(pg.sql.contains("excluded.\"email\""), "{}", pg.sql);
        assert!(!pg.sql.contains("o''x"), "{}", pg.sql);
        assert_eq!(pg.values, values);
        let ms = upsert_bound(None, "u", &columns, &key, &values, Dialect::SqlServer);
        assert!(ms.sql.contains("(@p1, @p2)"), "{}", ms.sql);
        assert_eq!(ms.values.len(), 2);
    }
}
