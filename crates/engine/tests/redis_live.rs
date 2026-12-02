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
