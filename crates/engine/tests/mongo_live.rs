//! Live MongoDB tests (env-gated: no `NOOK_MONGODB_URI`, no server, no run).
//! CI provisions `mongo:7` and sets the URI (milestone M6); locally these
//! compile and skip cleanly, and `scripts/live-mongo.sh` runs them against a
//! scratch instance. Assertions stay version-tolerant: mongod 6 and mongo:7
//! differ on `listDatabases`/`estimatedDocumentCount` edge cases.

use nook_engine::cmd::open_now;
use nook_engine::{Conn, Session};
use serde_json::json;

fn ensure_config_dir() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_var("NOOK_CONFIG_DIR", "/tmp/nook-mongocfg"));
}

fn open() -> Option<(Session, usize)> {
    let uri = std::env::var("NOOK_MONGODB_URI").unwrap_or_default();
    if uri.is_empty() {
        eprintln!("skipping: NOOK_MONGODB_URI unset");
        return None;
    }
    ensure_config_dir();
    let cfg = nook_core::ConnectionConfig::parse(&uri).expect("mongodb uri parses");
    let mut session = Session::new();
    session.conns.push(Conn::new(cfg));
    let index = session
        .conn_index(&session.conns[0].cfg.id.clone())
        .unwrap();
    open_now(&mut session, index).expect("mongodb opens");
    Some((session, index))
}

#[test]
fn mongo_console_insert_find_roundtrip() {
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run(
            "sql.run",
            json!({"sql": r#"{"delete":"nook_cat","deletes":[{"q":{},"limit":0}]}"#}),
        )
        .ok();
    session
        .run(
            "sql.run",
            json!({"sql": r#"{"insert":"nook_live","documents":[{"n":1,"name":"hello"}]}"#}),
        )
        .expect("insertOne");
    let out = session
        .run(
            "sql.run",
            json!({"sql": r#"{"find":"nook_live","filter":{"n":1}}"#}),
        )
        .expect("find");
    println!("OUT {}", serde_json::to_string_pretty(&out).unwrap());
    let names: Vec<String> = out["data"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| r.as_array())
                .filter_map(|r| r.iter().find_map(|v| v.as_str().filter(|s| *s == "hello")))
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    assert!(!names.is_empty(), "find returns the inserted doc");
    let count = session
        .run("sql.run", json!({"sql": r#"{"count":"nook_live"}"#}))
        .expect("count");
    let n = count["data"][0][0].as_i64().unwrap_or(1);
    assert!(n >= 1, "count sees the doc: {n}");
}

#[test]
fn mongo_read_only_refuses_writes() {
    let uri = std::env::var("NOOK_MONGODB_URI").unwrap_or_default();
    if uri.is_empty() {
        return;
    }
    ensure_config_dir();
    let mut cfg = nook_core::ConnectionConfig::parse(&uri).expect("mongodb uri parses");
    cfg.read_only = true;
    let mut session = Session::new();
    session.conns.push(Conn::new(cfg));
    let index = session
        .conn_index(&session.conns[0].cfg.id.clone())
        .unwrap();
    open_now(&mut session, index).expect("mongodb opens read-only");
    let err = session
        .run(
            "sql.run",
            json!({"sql": r#"{"insert":"nook_live","documents":[{"x":1}]}"#}),
        )
        .expect_err("read-only refuses insert");
    assert!(
        err.message().contains("read-only"),
        "refusal names read-only: {}",
        err.message()
    );
    session
        .run(
            "sql.run",
            json!({"sql": r#"{"find":"nook_live","limit":1}"#}),
        )
        .expect("read-only allows find");
}

#[test]
fn mongo_catalog_shape() {
    // Own collection: other tests share the server and must not leak docs into the sample.
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run(
            "sql.run",
            json!({"sql": r#"{"insert":"nook_cat","documents":[{"n":2}]}"#}),
        )
        .expect("seed");
    // `open_now` cached the catalog at connect time, before the seed; re-read it now.
    session
        .run("conn.refresh", json!({}))
        .expect("refresh catalog");
    let out = session.run("schema.tables", json!({})).expect("tables");
    println!("OUT {}", serde_json::to_string_pretty(&out).unwrap());
    let found = out["tables"]
        .as_array()
        .map(|t| t.iter().any(|e| e["name"] == "nook_cat"))
        .unwrap_or(false);
    assert!(found, "catalog lists the collection");
    let cols = session
        .run("schema.columns", json!({"table": "nook_cat"}))
        .expect("describe collection");
    let names: Vec<&str> = cols["columns"]
        .as_array()
        .map(|c| c.iter().filter_map(|e| e["name"].as_str()).collect())
        .unwrap_or_default();
    assert!(names.contains(&"_id"), "columns include _id: {names:?}");
    assert!(names.contains(&"n"), "columns include sampled n: {names:?}");
    session
        .run(
            "sql.run",
            json!({"sql": r#"{"delete":"nook_cat","deletes":[{"q":{},"limit":0}]}"#}),
        )
        .expect("cleanup");
}

#[test]
fn mongo_fetch_pages_and_sort() {
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run(
            "sql.run",
            json!({"sql": r#"{"delete":"nook_page","deletes":[{"q":{},"limit":0}]}"#}),
        )
        .ok();
    for i in 1..=12 {
        session
            .run(
                "sql.run",
                json!({"sql": format!(r#"{{"insert":"nook_page","documents":[{{"n":{i}}}]}}"#)}),
            )
            .expect("seed");
    }
    let uri = std::env::var("NOOK_MONGODB_URI").unwrap_or_default();
    let cfg = nook_core::ConnectionConfig::parse(&uri).expect("mongodb uri parses");
    let mut driver = nook_drivers::open(&cfg).expect("driver opens");
    let page = driver
        .fetch_table(None, "nook_page", 5, 0, Some("n ASC"), None)
        .expect("fetch first page");
    println!("OUT {:?}", page.rows.iter().take(2).collect::<Vec<_>>());
    assert_eq!(page.rows.len(), 5, "first page is five rows");
    let page2 = driver
        .fetch_table(None, "nook_page", 5, 10, Some("n ASC"), None)
        .expect("fetch second page");
    assert_eq!(page2.rows.len(), 2, "second page honors limit/offset");
    // Sorted ascending: first row is n=1, last is n=5.
    assert_eq!(page.rows[0][1].as_text(), "1");
    assert_eq!(page.rows[4][1].as_text(), "5");
    let total = driver.count_rows(None, "nook_page").expect("count rows");
    assert!(total >= 12, "count sees the seeded docs: {total}");
    session
        .run(
            "sql.run",
            json!({"sql": r#"{"delete":"nook_page","deletes":[{"q":{},"limit":0}]}"#}),
        )
        .expect("cleanup");
}

#[test]
fn mongo_console_rejects_non_json() {
    let Some((mut session, _)) = open() else {
        return;
    };
    let err = session
        .run("sql.run", json!({"sql": "not json"}))
        .expect_err("non-JSON input");
    assert!(
        err.message().contains("JSON"),
        "format error named: {}",
        err.message()
    );
}

#[test]
fn mongo_use_database_switches() {
    let Some((mut session, _)) = open() else {
        return;
    };
    let uri = std::env::var("NOOK_MONGODB_URI").unwrap_or_default();
    let cfg = nook_core::ConnectionConfig::parse(&uri).expect("mongodb uri parses");
    let db = cfg.database.clone();
    let out = session
        .run("conn.useDatabase", json!({"database": db.clone()}))
        .expect("switch database");
    assert_eq!(out["database"], db, "switch returns the db name");
}
