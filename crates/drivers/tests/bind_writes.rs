//! Env-gated: the write paths bind their values, so each engine's own string rules never see them.
//!
//! Runs against a real server when its URI is present and returns silently otherwise, which is how
//! the other live batteries in this directory behave. The row under test is the one a literal cannot
//! survive: a backslash (MySQL's c-style escapes, PostgreSQL's `standard_conforming_strings`), an
//! empty string (which a prepared path must not turn into NULL), an apostrophe, an emoji, and bytes
//! that are neither UTF-8 nor printable.

use nook_core::{placeholder, ConnectionConfig, Dialect, Value};
use nook_drivers::{open, Driver};

/// Open the driver named by `env`, or return `None` when the battery was not asked to run.
fn driver(env: &str) -> Option<(Box<dyn Driver>, Dialect)> {
    let uri = std::env::var(env).unwrap_or_default();
    if uri.trim().is_empty() {
        return None;
    }
    let cfg = ConnectionConfig::parse(&uri).expect("uri parses");
    let driver = open(&cfg).expect("connects");
    let dialect = driver.dialect().expect("a SQL driver");
    Some((driver, dialect))
}

fn probe(env: &str) {
    let Some((mut driver, dialect)) = driver(env) else {
        return;
    };
    let (text_ty, bin_ty) = match dialect {
        Dialect::Postgres => ("text", "bytea"),
        Dialect::MySql => ("varchar(64)", "varbinary(64)"),
        Dialect::SqlServer => ("nvarchar(64)", "varbinary(64)"),
        Dialect::Sqlite => ("text", "blob"),
    };
    let table = format!("nook_bind_probe_{}", std::process::id());
    let create = format!("create table {table} (s {text_ty}, b {bin_ty})");
    let drop = format!("drop table {table}");
    driver.run(&drop, 0).ok();
    driver.run(&create, 0).expect("scratch table");

    let text = [
        Value::text("it's"),
        Value::text(""),
        Value::text("back\\slash"),
        Value::text("🙂"),
    ];
    let blob = Value::Bytes(vec![0x00, 0x27, 0xff, 0x5c]);
    let insert = format!(
        "insert into {table} (s, b) values ({}, {})",
        placeholder(dialect, 1),
        placeholder(dialect, 2)
    );
    for t in &text {
        driver
            .run_prepared(&insert, &[t.clone(), blob.clone()], 0)
            .expect("bound insert");
    }

    let select = format!("select s, b from {table} order by s");
    let rs = driver.run_prepared(&select, &[], 100).expect("read back");
    let mut seen: Vec<String> = Vec::new();
    for row in &rs.rows {
        let stored = row.get(1).cloned().unwrap_or(Value::Null);
        assert_eq!(
            stored, blob,
            "the blob came back as something else on {dialect:?}"
        );
        seen.push(
            row.first()
                .map(|v| match v {
                    Value::Text(s) | Value::Json(s) => s.clone(),
                    other => other.display(),
                })
                .unwrap_or_default(),
        );
    }
    seen.sort();
    let mut expected: Vec<String> = text
        .iter()
        .map(|v| match v {
            Value::Text(s) => s.clone(),
            other => other.display(),
        })
        .collect();
    expected.sort();
    assert_eq!(seen, expected, "a value changed in the round trip");

    // An update that matches no row must say so: `grid.apply` refuses an edit on this count.
    let update = format!(
        "update {table} set b = {} where s = {}",
        placeholder(dialect, 1),
        placeholder(dialect, 2)
    );
    let none = driver
        .run_prepared(&update, &[blob.clone(), Value::text("no such row")], 0)
        .expect("bound update");
    assert_eq!(none.affected, 0, "an update matching no row reported a row");

    // MySQL counts rows *changed*, not matched, so this writes a different value on purpose.
    let changed = Value::Bytes(vec![0x01]);
    let one = driver
        .run_prepared(&update, &[changed, Value::text("it's")], 0)
        .expect("bound update");
    assert_eq!(one.affected, 1, "one matching row was not reported");

    driver.run(&drop, 0).expect("scratch table dropped");
}

#[test]
fn postgres_binds_what_a_literal_cannot_carry() {
    probe("NOOK_PG_URI");
}

#[test]
fn mysql_binds_what_a_literal_cannot_carry() {
    probe("NOOK_MYSQL_URI");
}

#[test]
fn sqlserver_binds_what_a_literal_cannot_carry() {
    probe("NOOK_SQLSERVER_URI");
}
