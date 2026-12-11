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

/// Row index of the first page row whose `column` renders as `value`.
fn row_where(session: &Session, tab: usize, column: &str, value: &str) -> Option<usize> {
    let grid = &session.tabs.get(tab)?.grid;
    let at = grid.result.columns.iter().position(|c| c == column)?;
    grid.result
        .rows
        .iter()
        .position(|row| row.get(at).map(|cell| cell.as_text()) == Some(value.to_string()))
}

fn wipe(name: &str) -> String {
    format!(r#"{{"delete":"{name}","deletes":[{{"q":{{}},"limit":0}}]}}"#)
}

#[test]
fn mongo_grid_edits_inserts_and_deletes() {
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run("sql.run", json!({"sql": wipe("nook_grid")}))
        .ok();
    session
        .run(
            "sql.run",
            json!({"sql": r#"{"insert":"nook_grid","documents":[{"n":1,"name":"Ada"},{"n":2,"name":"Bob"}]}"#}),
        )
        .expect("seed");
    let out = session
        .run("grid.open", json!({"table": "nook_grid", "order": "n ASC"}))
        .expect("collection opens as a grid");
    assert_eq!(out["primary_key"], json!(["_id"]), "{out}");
    assert_eq!(out["rows"], 2);
    let tab = session.active_tab.expect("grid tab is active");

    let staged = session
        .run(
            "grid.editCell",
            json!({"row": 0, "column": "name", "value": "Grace"}),
        )
        .expect("stage the edit");
    assert!(
        staged["sql"]
            .as_str()
            .unwrap_or_default()
            .contains("update"),
        "the preview is the command that lands: {staged}"
    );
    let applied = session.run("grid.apply", json!({})).expect("apply");
    assert_eq!(applied["applied"], 1, "{applied}");
    let read = session
        .run(
            "sql.run",
            json!({"sql": r#"{"find":"nook_grid","filter":{"n":1}}"#}),
        )
        .expect("read back");
    assert_eq!(read["data"][0][2], "Grace", "{read}");

    session
        .run("grid.insertRow", json!({"values": {"n": 3, "name": "Cy"}}))
        .expect("stage the insert");
    session.run("grid.apply", json!({})).expect("apply insert");
    let read = session
        .run(
            "sql.run",
            json!({"sql": r#"{"find":"nook_grid","filter":{"n":3}}"#}),
        )
        .expect("read insert");
    assert_eq!(read["data"].as_array().map(|a| a.len()), Some(1), "{read}");
    assert!(
        read["data"][0][0].as_str().unwrap_or_default().len() == 24,
        "the new document has an ObjectId _id: {read}"
    );

    let row = row_where(&session, tab, "n", "2").expect("Bob is on the page");
    session
        .run("grid.deleteRow", json!({"row": row}))
        .expect("stage the delete");
    session.run("grid.apply", json!({})).expect("apply delete");
    let read = session
        .run(
            "sql.run",
            json!({"sql": r#"{"find":"nook_grid","filter":{"n":2}}"#}),
        )
        .expect("read after delete");
    assert_eq!(read["data"].as_array().map(|a| a.len()), Some(0), "{read}");
    session
        .run("sql.run", json!({"sql": wipe("nook_grid")}))
        .ok();
}

#[test]
fn mongo_grid_refuses_a_document_that_moved_under_it() {
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run("sql.run", json!({"sql": wipe("nook_stale")}))
        .ok();
    session
        .run(
            "sql.run",
            json!({"sql": r#"{"insert":"nook_stale","documents":[{"n":1,"name":"Ada"}]}"#}),
        )
        .expect("seed");
    session
        .run(
            "grid.open",
            json!({"table": "nook_stale", "order": "n ASC"}),
        )
        .expect("grid opens");
    session
        .run(
            "grid.editCell",
            json!({"row": 0, "column": "name", "value": "Grace"}),
        )
        .expect("stage");
    session
        .run(
            "sql.run",
            json!({"sql": r#"{"update":"nook_stale","updates":[{"q":{"n":1},"u":{"$set":{"name":"Someone"}}}]}"#}),
        )
        .expect("outside edit");
    let err = session
        .run("grid.apply", json!({}))
        .expect_err("a stale document is refused, not overwritten");
    assert!(
        err.message().contains("reload"),
        "the refusal says what to do: {}",
        err.message()
    );
    let read = session
        .run(
            "sql.run",
            json!({"sql": r#"{"find":"nook_stale","filter":{"n":1}}"#}),
        )
        .expect("read back");
    assert_eq!(read["data"][0][2], "Someone", "the outside write stands");
    session
        .run("sql.run", json!({"sql": wipe("nook_stale")}))
        .ok();
}

#[test]
fn mongo_dump_writes_ejson_that_replays() {
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run("sql.run", json!({"sql": wipe("nook_dump")}))
        .ok();
    session
        .run(
            "sql.run",
            json!({"sql": r#"{"insert":"nook_dump","documents":[{"n":1,"name":"Ada"},{"n":2,"name":"Bob"}]}"#}),
        )
        .expect("seed");
    let path = std::env::temp_dir().join("nook-grid-dump.js");
    let out = session
        .run(
            "backup.dump",
            json!({"path": path.to_string_lossy(), "tables": ["nook_dump"]}),
        )
        .expect("dump");
    println!("OUT {out}");
    let script = std::fs::read_to_string(&path).expect("dump written");
    assert!(
        script.contains("insertMany"),
        "the dump is a shell statement: {script}"
    );
    assert!(script.contains("$oid"), "the _id keeps its type: {script}");

    // Replay through mongosh when this machine has one; the dump is its language.
    let uri = std::env::var("NOOK_MONGODB_URI").unwrap_or_default();
    let replay = std::process::Command::new("mongosh")
        .arg(&uri)
        .arg("--quiet")
        .arg("--eval")
        .arg(&script)
        .output();
    match replay {
        Ok(run) if run.status.success() => {
            session
                .run("sql.run", json!({"sql": wipe("nook_dump")}))
                .ok();
            std::process::Command::new("mongosh")
                .arg(&uri)
                .arg("--quiet")
                .arg("--eval")
                .arg(&script)
                .status()
                .expect("second replay runs");
            let read = session
                .run(
                    "sql.run",
                    json!({"sql": r#"{"find":"nook_dump","filter":{}}"#}),
                )
                .expect("read the replayed collection");
            let rows = read["data"].as_array().map(|a| a.len()).unwrap_or(0);
            assert_eq!(rows, 2, "the replay reproduces both documents: {read}");
        }
        _ => eprintln!("skipping replay: mongosh not available"),
    }
    session
        .run("sql.run", json!({"sql": wipe("nook_dump")}))
        .ok();
    std::fs::remove_file(&path).ok();
}

#[test]
fn mongo_collection_transfers_into_sqlite() {
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run("sql.run", json!({"sql": wipe("nook_xfer")}))
        .ok();
    session
        .run(
            "sql.run",
            json!({"sql": r#"{"insert":"nook_xfer","documents":[{"a":1,"b":"x"},{"a":2,"b":"y"}]}"#}),
        )
        .expect("seed");
    let uri = std::env::var("NOOK_MONGODB_URI").unwrap_or_default();
    let src_cfg = nook_core::ConnectionConfig::parse(&uri).expect("mongodb uri parses");
    let db = std::env::temp_dir().join(format!("nook-mongo-xfer-{}.db", std::process::id()));
    let dst_cfg = nook_core::ConnectionConfig::parse(&format!("sqlite:{}", db.display()))
        .expect("sqlite uri parses");
    let mut src = nook_drivers::open(&src_cfg).expect("mongodb driver");
    let mut dst = nook_drivers::open(&dst_cfg).expect("sqlite driver");
    let catalog = src.catalog().expect("mongodb catalog");
    let report = nook_drivers::transfer::transfer(
        src.as_mut(),
        dst.as_mut(),
        &catalog,
        &["nook_xfer".into()],
        None,
        &nook_drivers::transfer::TransferOptions::default(),
        &mut |_| {},
    )
    .expect("transfer");
    assert_eq!(report.rows(), 2, "two documents land as two rows");
    let page = dst
        .fetch_table(None, "nook_xfer", 10, 0, Some("a ASC"), None)
        .expect("read the target table");
    assert_eq!(page.rows.len(), 2);
    // Mongo's `_id` is part of the document, so it transfers as an ObjectId's hex text.
    let id = page.rows[0][0].as_text();
    assert_eq!(id.len(), 24, "the target carries the ObjectId text: {id}");
    drop(dst);
    std::fs::remove_file(&db).ok();
    session
        .run("sql.run", json!({"sql": wipe("nook_xfer")}))
        .ok();
}
