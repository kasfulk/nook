//! Structured query builders: one place that compiles filters, ordering, grouping and aggregates
//! into SQL. Values go through the filter compiler, never through string interpolation.

use nook_core::{quote_ident, quote_qualified, Dialect, Error, Result};
use nook_model::Table;

use crate::{filter, report};

#[derive(Debug, Clone)]
pub struct Order {
    pub column: String,
    pub desc: bool,
}

/// `func` comes from [`report::aggregates()`]; `column` is only omitted for `count`.
#[derive(Debug, Clone)]
pub struct Agg {
    pub func: String,
    pub column: Option<String>,
    pub alias: String,
}

/// The row cap every builder shares. A caller's `usize` is hostile input: clamp before it reaches
/// SQL so a `usize::MAX` cannot produce an absurd `LIMIT` a server refuses to plan.
pub fn limit_tail(dialect: Dialect, limit: usize) -> String {
    let limit = limit.clamp(1, 100_000);
    if dialect == Dialect::SqlServer {
        format!(" OFFSET 0 ROWS FETCH NEXT {limit} ROWS ONLY")
    } else {
        format!(" LIMIT {limit}")
    }
}

fn missing_column(table: &Table, column: &str) -> Error {
    Error::not_found(format!("{} has no column '{column}'", table.name))
}

fn check_column(table: &Table, column: &str) -> Result<()> {
    if table.column(column).is_some() {
        Ok(())
    } else {
        Err(missing_column(table, column))
    }
}

/// `SELECT *` with the conditions, ordering and row cap a find builder collected.
pub fn find_sql(
    table: &Table,
    filters: &[filter::Filter],
    order: &[Order],
    limit: usize,
    dialect: Dialect,
) -> Result<String> {
    for o in order {
        check_column(table, &o.column)?;
    }
    let mut sql = format!(
        "SELECT * FROM {}",
        quote_qualified(table.schema.as_deref(), &table.name, dialect)
    );
    let where_clause = filter::compile(filters, dialect)?;
    if !where_clause.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&where_clause);
    }
    // OFFSET/FETCH on SQL Server needs an ORDER BY even when the user asked for none.
    if order.is_empty() && dialect == Dialect::SqlServer {
        sql.push_str(" ORDER BY (SELECT NULL)");
    } else if !order.is_empty() {
        let parts: Vec<String> = order
            .iter()
            .map(|o| {
                format!(
                    "{}{}",
                    quote_ident(&o.column, dialect),
                    if o.desc { " DESC" } else { " ASC" }
                )
            })
            .collect();
        sql.push_str(" ORDER BY ");
        sql.push_str(&parts.join(", "));
    }
    sql.push_str(&limit_tail(dialect, limit));
    sql.push(';');
    Ok(sql)
}

fn aggregate_expr(table: &Table, agg: &Agg, dialect: Dialect) -> Result<String> {
    let func = agg.func.trim().to_ascii_lowercase();
    if func == "count" && agg.column.is_none() {
        return Ok("count(*)".to_string());
    }
    let column = agg
        .column
        .as_deref()
        .ok_or_else(|| Error::config(format!("'{func}' needs a column")))?;
    check_column(table, column)?;
    let quoted = quote_ident(column, dialect);
    match func.as_str() {
        "count distinct" | "distinct" => Ok(format!("count(distinct {quoted})")),
        "count" | "sum" | "avg" | "min" | "max" => Ok(format!("{func}({quoted})")),
        other => Err(Error::config(format!(
            "unknown aggregate '{other}'; try {}",
            report::aggregates().join(", ")
        ))),
    }
}

/// Grouped columns and aggregates as one `SELECT`, with no `HAVING` or `ORDER BY` the caller did
/// not offer. The expressions follow `report::aggregate_sql` so the two builders agree.
pub fn aggregate_sql(
    table: &Table,
    group: &[String],
    aggs: &[Agg],
    limit: usize,
    dialect: Dialect,
) -> Result<String> {
    if aggs.is_empty() {
        return Err(Error::config("pass at least one aggregate in \"aggs\""));
    }
    for column in group {
        check_column(table, column)?;
    }
    let mut parts: Vec<String> = group
        .iter()
        .enumerate()
        .map(|(i, column)| format!("{} AS \"c{i}\"", quote_ident(column, dialect)))
        .collect();
    for agg in aggs {
        let expr = aggregate_expr(table, agg, dialect)?;
        parts.push(format!("{expr} AS {}", quote_ident(&agg.alias, dialect)));
    }
    let mut sql = format!(
        "SELECT {} FROM {}",
        parts.join(", "),
        quote_qualified(table.schema.as_deref(), &table.name, dialect)
    );
    if !group.is_empty() {
        let by: Vec<String> = group.iter().map(|c| quote_ident(c, dialect)).collect();
        sql.push_str(" GROUP BY ");
        sql.push_str(&by.join(", "));
    }
    if dialect == Dialect::SqlServer {
        sql.push_str(" ORDER BY (SELECT NULL)");
    }
    sql.push_str(&limit_tail(dialect, limit));
    sql.push(';');
    Ok(sql)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> Table {
        let mut t = Table::new(None, "orders");
        t.columns = vec![
            nook_model::Column {
                name: "id".into(),
                ..Default::default()
            },
            nook_model::Column {
                name: "total".into(),
                ..Default::default()
            },
        ];
        t
    }

    #[test]
    fn sql_server_find_without_order_has_a_placeholder_order_by() {
        let sql = find_sql(&table(), &[], &[], 10, Dialect::SqlServer).expect("sql");
        assert!(sql.ends_with("ORDER BY (SELECT NULL) OFFSET 0 ROWS FETCH NEXT 10 ROWS ONLY;"));
    }

    #[test]
    fn sql_server_aggregate_has_a_placeholder_order_by() {
        let agg = Agg {
            func: "count".into(),
            column: None,
            alias: "count_all".into(),
        };
        let sql = aggregate_sql(&table(), &[], &[agg], 10, Dialect::SqlServer).expect("sql");
        assert!(sql.ends_with("ORDER BY (SELECT NULL) OFFSET 0 ROWS FETCH NEXT 10 ROWS ONLY;"));
    }

    #[test]
    fn postgres_find_ends_with_a_plain_limit() {
        let sql = find_sql(&table(), &[], &[], 10, Dialect::Postgres).expect("sql");
        assert!(sql.ends_with("LIMIT 10;"));
    }
}
