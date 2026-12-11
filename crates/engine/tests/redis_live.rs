//! Live Redis tests (env-gated: no `NOOK_REDIS_URI`, no server, no run).
//! CI provisions `redis:7-alpine` and sets the URI (milestone M6); locally these
//! compile and skip cleanly, and `scripts/live-redis.sh` runs them against a
//! scratch instance.

use nook_engine::cmd::open_now;
use nook_engine::{Conn, Session};
use serde_json::json;

fn ensure_config_dir() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_var("NOOK_CONFIG_DIR", "/tmp/nook-rediscfg"));
}

fn open() -> Option<(Session, usize)> {
    let uri = std::env::var("NOOK_REDIS_URI").unwrap_or_default();
    if uri.is_empty() {
        return None;
    }
    ensure_config_dir();
    let cfg = nook_core::ConnectionConfig::parse(&uri).expect("redis uri parses");
    let mut session = Session::new();
    session.conns.push(Conn::new(cfg));
    let index = session
        .conn_index(&session.conns[0].cfg.id.clone())
        .unwrap();
    open_now(&mut session, index).expect("redis opens");
    Some((session, index))
}

#[test]
fn redis_console_set_get_del_roundtrip() {
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run("sql.run", json!({"sql": "DEL nook:live"}))
        .expect("del first");
    session
        .run("sql.run", json!({"sql": "SET nook:live 1"}))
        .expect("set");
    let out = session
        .run("sql.run", json!({"sql": "GET nook:live"}))
        .expect("get");
    println!("OUT {}", serde_json::to_string_pretty(&out).unwrap());
    assert_eq!(out["data"][0][0], "1");
    let out = session
        .run("sql.run", json!({"sql": "DEL nook:live"}))
        .expect("del");
    assert_eq!(out["data"][0][0], 1);
    let out = session
        .run("sql.run", json!({"sql": "GET nook:live"}))
        .expect("get missing");
    assert!(out["data"][0][0].is_null(), "missing key reads as NULL");
}

#[test]
fn redis_read_only_refuses_writes() {
    let uri = std::env::var("NOOK_REDIS_URI").unwrap_or_default();
    if uri.is_empty() {
        return;
    }
    ensure_config_dir();
    let mut cfg = nook_core::ConnectionConfig::parse(&uri).expect("redis uri parses");
    cfg.read_only = true;
    let mut session = Session::new();
    session.conns.push(Conn::new(cfg));
    let index = session
        .conn_index(&session.conns[0].cfg.id.clone())
        .unwrap();
    open_now(&mut session, index).expect("redis opens read-only");
    let err = session
        .run("sql.run", json!({"sql": "SET nook:ro 1"}))
        .expect_err("read-only refuses SET");
    assert!(
        err.message().contains("read-only"),
        "refusal names read-only: {}",
        err.message()
    );
    session
        .run("sql.run", json!({"sql": "PING"}))
        .expect("read-only allows PING");
}

#[test]
fn redis_catalog_shape() {
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run("sql.run", json!({"sql": "SET nook:cat 1"}))
        .expect("set");
    let out = session.run("schema.tables", json!({})).expect("tables");
    println!("OUT {}", serde_json::to_string_pretty(&out).unwrap());
    let keys = out["tables"]
        .as_array()
        .map(|t| t.iter().any(|e| e["name"] == "keys"))
        .unwrap_or(false);
    assert!(keys, "catalog lists the keys table");
    let cols = session
        .run("schema.columns", json!({"table": "keys"}))
        .expect("describe keys");
    let names: Vec<&str> = cols["columns"]
        .as_array()
        .map(|c| c.iter().filter_map(|e| e["name"].as_str()).collect())
        .unwrap_or_default();
    assert_eq!(names, vec!["key", "type", "ttl", "length", "preview"]);
    session
        .run("sql.run", json!({"sql": "DEL nook:cat"}))
        .expect("del");
}

#[test]
fn redis_fetch_pages_and_ttl() {
    let Some((mut session, _)) = open() else {
        return;
    };
    for i in 0..30 {
        session
            .run("sql.run", json!({"sql": format!("SET nook:k{i:02} v{i}")}))
            .expect("seed");
    }
    session
        .run("sql.run", json!({"sql": "SET nook:ttl 1 EX 60"}))
        .expect("ttl seed");
    let size = session
        .run("sql.run", json!({"sql": "DBSIZE"}))
        .expect("dbsize");
    let total = size["data"][0][0].as_i64().unwrap_or(0);
    assert!(total >= 30, "at least the seeded keys");
    // Grid tabs refuse non-SQL. The keys grid is paged straight through the driver,
    // which is what `fetch_table`'s SCAN walk paginates (offset/limit held by ask).
    let uri = std::env::var("NOOK_REDIS_URI").unwrap_or_default();
    let cfg = nook_core::ConnectionConfig::parse(&uri).expect("redis uri parses");
    let mut driver = nook_drivers::open(&cfg).expect("driver opens");
    let page = driver
        .fetch_table(Some("db0"), "keys", 10, 0, None, None)
        .expect("fetch first page");
    println!("OUT {:?}", page.rows.iter().take(2).collect::<Vec<_>>());
    assert_eq!(page.rows.len(), 10, "first page is ten rows");
    assert!(page.truncated, "thirty-one keys page with more behind");
    let page2 = driver
        .fetch_table(Some("db0"), "keys", 5, 10, None, None)
        .expect("fetch second page");
    assert_eq!(page2.rows.len(), 5, "second page honors limit/offset");
    let ttl = session
        .run("sql.run", json!({"sql": "TTL nook:ttl"}))
        .expect("ttl");
    let ttl = ttl["data"][0][0].as_i64().unwrap_or(-1);
    assert!((1..=60).contains(&ttl), "TTL is positive: {ttl}");
    for i in 0..30 {
        session
            .run("sql.run", json!({"sql": format!("DEL nook:k{i:02}")}))
            .expect("cleanup");
    }
    session
        .run("sql.run", json!({"sql": "DEL nook:ttl"}))
        .expect("cleanup ttl");
}

#[test]
fn redis_status_variables_processes_users() {
    let Some((mut session, _)) = open() else {
        return;
    };
    let status = session.run("monitor.status", json!({})).expect("status");
    println!("OUT {}", serde_json::to_string_pretty(&status).unwrap());
    assert!(
        !status["status"]
            .as_array()
            .map(|a| a.is_empty())
            .unwrap_or(true)
            || status.is_object()
    );
    let vars = session
        .run("monitor.variables", json!({}))
        .expect("variables");
    assert!(vars.is_object(), "variables returns an object");
    let procs = session
        .run("monitor.processes", json!({}))
        .expect("processes");
    assert!(
        !procs["sessions"]
            .as_array()
            .map(|a| a.is_empty())
            .unwrap_or(true),
        "clients listed"
    );
    let users = session.run("priv.users", json!({})).expect("users");
    let names: Vec<&str> = users["users"]
        .as_array()
        .map(|u| u.iter().filter_map(|e| e["display"].as_str()).collect())
        .unwrap_or_default();
    assert!(
        names.contains(&"default"),
        "default ACL user listed: {names:?}"
    );
    let granted = session
        .run("priv.grants", json!({"user": "default"}))
        .expect("grants");
    assert!(granted.is_object(), "grants returns an object");
    let db = session
        .run("conn.useDatabase", json!({"database": "db0"}))
        .expect("switch to current database");
    assert_eq!(db["database"], "db0", "switch returns the db label");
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

#[test]
fn redis_hash_grid_edits_inserts_and_deletes() {
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run("sql.run", json!({"sql": "DEL nookgridg:1"}))
        .expect("clean");
    session
        .run("sql.run", json!({"sql": "HSET nookgridg:1 name Ada"}))
        .expect("seed");
    let out = session
        .run("grid.open", json!({"table": "db0.hash:nookgridg:"}))
        .expect("hash opens as a grid");
    assert_eq!(out["primary_key"], json!(["key", "field"]), "{out}");
    assert_eq!(out["rows"], 1, "one field is one row: {out}");
    let tab = session.active_tab.expect("grid tab is active");

    let staged = session
        .run(
            "grid.editCell",
            json!({"row": 0, "column": "value", "value": "Grace"}),
        )
        .expect("stage the field edit");
    assert!(
        staged["sql"].as_str().unwrap_or_default().contains("HSET"),
        "the preview is the command that lands: {staged}"
    );
    let applied = session.run("grid.apply", json!({})).expect("apply");
    assert_eq!(applied["applied"], 1, "{applied}");
    assert_eq!(applied["transactional"], false);
    let read = session
        .run("sql.run", json!({"sql": "HGET nookgridg:1 name"}))
        .expect("read back");
    assert_eq!(read["data"][0][0], "Grace");

    session
        .run(
            "grid.insertRow",
            json!({"values": {"key": "nookgridg:1", "field": "age", "value": "36"}}),
        )
        .expect("stage the insert");
    session.run("grid.apply", json!({})).expect("apply insert");
    let read = session
        .run("sql.run", json!({"sql": "HGET nookgridg:1 age"}))
        .expect("read insert");
    assert_eq!(read["data"][0][0], "36");

    let row = row_where(&session, tab, "field", "age").expect("the new field is on the page");
    session
        .run("grid.deleteRow", json!({"row": row}))
        .expect("stage the delete");
    session.run("grid.apply", json!({})).expect("apply delete");
    let read = session
        .run("sql.run", json!({"sql": "HGET nookgridg:1 age"}))
        .expect("read after delete");
    assert!(read["data"][0][0].is_null(), "the field is gone");
    session
        .run("sql.run", json!({"sql": "DEL nookgridg:1"}))
        .ok();
}

#[test]
fn redis_grid_refuses_a_field_that_moved_under_it() {
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run("sql.run", json!({"sql": "DEL nookgrids:stale"}))
        .expect("clean");
    session
        .run("sql.run", json!({"sql": "HSET nookgrids:stale name Ada"}))
        .expect("seed");
    session
        .run("grid.open", json!({"table": "db0.hash:nookgrids:"}))
        .expect("grid opens");
    let row = row_where(
        &session,
        session.active_tab.unwrap(),
        "key",
        "nookgrids:stale",
    )
    .expect("the row is on the page");
    session
        .run(
            "grid.editCell",
            json!({"row": row, "column": "value", "value": "Grace"}),
        )
        .expect("stage");
    // Someone else edits the same field between the read and the apply.
    session
        .run(
            "sql.run",
            json!({"sql": "HSET nookgrids:stale name Someone"}),
        )
        .expect("outside edit");
    let err = session
        .run("grid.apply", json!({}))
        .expect_err("a stale field is refused, not overwritten");
    assert!(
        err.message().contains("reload"),
        "the refusal says what to do: {}",
        err.message()
    );
    let read = session
        .run("sql.run", json!({"sql": "HGET nookgrids:stale name"}))
        .expect("read back");
    assert_eq!(read["data"][0][0], "Someone", "the outside write stands");
    session
        .run("sql.run", json!({"sql": "DEL nookgrids:stale"}))
        .ok();
}

#[test]
fn redis_hash_dump_replays_into_the_same_fields() {
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run("sql.run", json!({"sql": "DEL nookgridd:dump"}))
        .expect("clean");
    let mut fields = String::new();
    for i in 0..40 {
        fields.push_str(&format!(" f{i} v{i}"));
    }
    session
        .run(
            "sql.run",
            json!({"sql": format!("HSET nookgridd:dump{fields}")}),
        )
        .expect("seed");
    let path = std::env::temp_dir().join("nook-grid-dump.redis");
    let out = session
        .run(
            "backup.dump",
            json!({"path": path.to_string_lossy(), "tables": ["db0.hash:nookgridd:"]}),
        )
        .expect("dump");
    println!("OUT {out}");
    assert_eq!(out["restorable"], false);
    let script = std::fs::read_to_string(&path).expect("dump written");
    assert!(script.contains("HSET"), "the dump is RESP: {script}");

    session
        .run("sql.run", json!({"sql": "DEL nookgridd:dump"}))
        .expect("wipe");
    session
        .run("sql.run", json!({"sql": script}))
        .expect("the dump replays as commands");
    for i in 0..40 {
        let read = session
            .run(
                "sql.run",
                json!({"sql": format!("HGET nookgridd:dump f{i}")}),
            )
            .expect("read back");
        assert_eq!(read["data"][0][0], format!("v{i}"));
    }
    session
        .run("sql.run", json!({"sql": "DEL nookgridd:dump"}))
        .ok();
    std::fs::remove_file(&path).ok();
}

#[test]
fn redis_hash_transfers_into_sqlite() {
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run("sql.run", json!({"sql": "DEL nookgridx:xfer"}))
        .expect("clean");
    session
        .run("sql.run", json!({"sql": "HSET nookgridx:xfer a 1 b 2"}))
        .expect("seed");
    let uri = std::env::var("NOOK_REDIS_URI").unwrap_or_default();
    let src_cfg = nook_core::ConnectionConfig::parse(&uri).expect("redis uri parses");
    let db = std::env::temp_dir().join(format!("nook-xfer-{}.db", std::process::id()));
    let dst_cfg = nook_core::ConnectionConfig::parse(&format!("sqlite:{}", db.display()))
        .expect("sqlite uri parses");
    let mut src = nook_drivers::open(&src_cfg).expect("redis driver");
    let mut dst = nook_drivers::open(&dst_cfg).expect("sqlite driver");
    let catalog = src.catalog().expect("redis catalog");
    let report = nook_drivers::transfer::transfer(
        src.as_mut(),
        dst.as_mut(),
        &catalog,
        &["db0.hash:nookgridx:".into()],
        None,
        &nook_drivers::transfer::TransferOptions::default(),
        &mut |_| {},
    )
    .expect("transfer");
    assert_eq!(report.rows(), 2, "two fields land as two rows");
    let page = dst
        .fetch_table(None, "hash:nookgridx:", 10, 0, None, None)
        .expect("read the target table");
    assert_eq!(page.rows.len(), 2);
    drop(dst);
    std::fs::remove_file(&db).ok();
    session
        .run("sql.run", json!({"sql": "DEL nookgridx:xfer"}))
        .ok();
}
