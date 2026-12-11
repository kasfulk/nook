//! Query builders and pinned results: compiled SQL is asserted byte for byte, and a pinned tab
//! keeps its rows when the source tab moves on.

use nook_engine::cmd::open_now;
use nook_engine::{Conn, Session, TabKind};
use serde_json::json;

struct Fixture {
    session: Session,
    conn: String,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        let guard = nook_engine::test_lock();
        let dir = std::env::temp_dir().join("nook-query-builders");
        let _ = std::fs::create_dir_all(&dir);
        std::env::set_var("NOOK_CONFIG_DIR", dir.join("config"));
        let path = dir.join(format!("{tag}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let cfg = nook_core::ConnectionConfig::parse(&format!("sqlite:{}", path.display()))
            .expect("a sqlite URI parses");
        let conn = cfg.id.clone();
        let mut session = Session::new();
        session.conns.push(Conn::new(cfg));
        let index = session.conn_index(&conn).expect("registered");
        open_now(&mut session, index).expect("sqlite opens");
        let mut f = Fixture {
            session,
            conn,
            _guard: guard,
        };
        f.run(
            "sql.run",
            json!({"conn": f.conn.clone(), "sql": "create table orders(id integer primary key, status text, total real, created_at text)"}),
        );
        f.run(
            "sql.run",
            json!({"conn": f.conn.clone(), "sql": "insert into orders values (1, 'live', 10.0, '2026-01-01'), (2, 'done', 20.0, '2026-01-02')"}),
        );
        // SQLite's catalog names the schema "main", but quote_qualified deliberately drops it for
        // SQLite; the assertions below use what the engine actually emits for this catalog.
        f.run("conn.refresh", json!({}));
        f
    }

    fn run(&mut self, id: &str, params: serde_json::Value) -> serde_json::Value {
        self.session
            .run(id, params)
            .unwrap_or_else(|e| panic!("{id} failed: {e}"))
    }

    fn try_run(
        &mut self,
        id: &str,
        params: serde_json::Value,
    ) -> nook_core::Result<serde_json::Value> {
        self.session.run(id, params)
    }

    fn with_conn(&self, mut params: serde_json::Value) -> serde_json::Value {
        params
            .as_object_mut()
            .expect("an object")
            .insert("conn".into(), json!(self.conn));
        params
    }

    fn find(&mut self, params: serde_json::Value) -> nook_core::Result<serde_json::Value> {
        self.session.run("sql.findBuilder", self.with_conn(params))
    }

    fn aggregate(&mut self, params: serde_json::Value) -> nook_core::Result<serde_json::Value> {
        self.session
            .run("sql.aggregateBuilder", self.with_conn(params))
    }
}

#[test]
fn find_builder_compiles_conditions_order_and_limit() {
    let mut f = Fixture::new("find");
    let out = f
        .find(json!({
            "table": "orders",
            "filters": [{"column": "status", "op": "=", "value": "live"}],
            "order": ["-id"],
            "limit": 200
        }))
        .expect("compiles");
    assert_eq!(
        out["sql"],
        "SELECT * FROM \"orders\" WHERE \"status\" = 'live' ORDER BY \"id\" DESC LIMIT 200;"
    );
    assert_eq!(out["conditions"], 1);
    assert_eq!(out["table"], "orders");
}

#[test]
fn find_builder_without_filters_or_order_is_a_plain_select() {
    let mut f = Fixture::new("find-plain");
    let out = f
        .find(json!({"table": "orders", "limit": 200}))
        .expect("compiles");
    assert_eq!(out["sql"], "SELECT * FROM \"orders\" LIMIT 200;");
}

#[test]
fn find_builder_refuses_unknown_columns_tables_and_bad_order() {
    let mut f = Fixture::new("find-bad");
    let filter_err = f
        .find(json!({
            "table": "orders",
            "filters": [{"column": "ctiy", "op": "=", "value": "x"}]
        }))
        .expect_err("a filter column the table lacks");
    assert!(filter_err
        .to_string()
        .contains("orders has no column 'ctiy'"));

    let order_err = f
        .find(json!({"table": "orders", "order": [{"column": "nope"}]}))
        .expect_err("an order column the table lacks");
    assert!(order_err
        .to_string()
        .contains("orders has no column 'nope'"));

    let shape_err = f
        .find(json!({"table": "orders", "order": {"column": "id"}}))
        .expect_err("an order object is not a list or a string");
    assert!(shape_err
        .to_string()
        .contains("parameter \"order\" must be a list"));

    let table_err = f.find(json!({"table": "missing"})).expect_err("no table");
    assert!(table_err.to_string().contains("no such table"));
}

#[test]
fn aggregate_builder_compiles_groups_and_functions() {
    let mut f = Fixture::new("agg");
    let out = f
        .aggregate(json!({
            "table": "orders",
            "group": ["status"],
            "aggs": [{"func": "sum", "column": "total", "alias": "total"}],
            "limit": 50
        }))
        .expect("compiles");
    assert_eq!(
        out["sql"],
        "SELECT \"status\" AS \"c0\", sum(\"total\") AS \"total\" FROM \"orders\" GROUP BY \"status\" LIMIT 50;"
    );
    assert_eq!(out["columns"], 2);
}

#[test]
fn aggregate_builder_without_a_group_counts_all_rows() {
    let mut f = Fixture::new("agg-count");
    let out = f
        .aggregate(json!({
            "table": "orders",
            "group": [],
            "aggs": [{"func": "count"}],
            "limit": 50
        }))
        .expect("compiles");
    assert_eq!(
        out["sql"],
        "SELECT count(*) AS \"count_all\" FROM \"orders\" LIMIT 50;"
    );
    assert_eq!(out["columns"], 1);
}

#[test]
fn aggregate_builder_refuses_empty_bad_and_unknown_parts() {
    let mut f = Fixture::new("agg-bad");
    let empty = f
        .aggregate(json!({"table": "orders", "aggs": []}))
        .expect_err("at least one aggregate");
    assert!(empty.to_string().contains("pass at least one aggregate"));

    let func = f
        .aggregate(json!({
            "table": "orders",
            "aggs": [{"func": "median", "column": "total"}]
        }))
        .expect_err("unknown function");
    assert!(func.to_string().contains("unknown aggregate 'median'"));

    let column = f
        .aggregate(json!({
            "table": "orders",
            "aggs": [{"func": "sum", "column": "ctiy"}]
        }))
        .expect_err("unknown column");
    assert!(column.to_string().contains("orders has no column 'ctiy'"));

    let group = f
        .aggregate(json!({
            "table": "orders",
            "group": ["ctiy"],
            "aggs": [{"func": "count"}]
        }))
        .expect_err("unknown group column");
    assert!(group.to_string().contains("orders has no column 'ctiy'"));
}

fn query_tab(f: &mut Fixture, sql: &str) -> usize {
    f.run("sql.newQuery", json!({"conn": f.conn.clone(), "sql": sql}));
    f.run("sql.run", json!({"sql": sql, "conn": f.conn.clone()}));
    f.session.active_tab.expect("the query tab is active")
}

#[test]
fn pin_result_survives_a_later_run_in_the_source_tab() {
    let mut f = Fixture::new("pin");
    let source = query_tab(&mut f, "select id, status from orders order by id");
    let pinned = f
        .try_run("sql.pinnedResult", json!({"statement": 0}))
        .expect("pin");
    let tab = pinned["tab"].as_u64().expect("tab index") as usize;
    assert_eq!(pinned["rows"], 2);
    assert_eq!(f.session.tabs[tab].kind, TabKind::Pinned);
    let rows = f.session.tabs[tab]
        .pinned
        .as_ref()
        .expect("pinned payload")
        .result
        .rows
        .clone();

    f.session.active_tab = Some(source);
    f.run(
        "sql.run",
        json!({"sql": "select 42 as answer", "conn": f.conn.clone()}),
    );
    assert_eq!(
        f.session.tabs[tab]
            .pinned
            .as_ref()
            .expect("still pinned")
            .result
            .rows,
        rows
    );
    assert_eq!(
        f.session.tabs[source].sql.results[0]
            .result
            .as_ref()
            .map(|r| r.row_count()),
        Some(1)
    );
}

#[test]
fn pin_result_refuses_a_statement_without_rows_and_a_read_only_editor() {
    let mut f = Fixture::new("pin-bad");
    query_tab(&mut f, "select id from orders");
    let err = f
        .try_run("sql.pinnedResult", json!({"statement": 3}))
        .expect_err("out of range");
    assert!(err.to_string().contains("no result 3"));

    // A run that fails records a statement with no result; pinning it must say so.
    let _ = f.try_run(
        "sql.run",
        json!({"sql": "select * from no_such_table", "conn": f.conn.clone()}),
    );
    let err = f
        .try_run("sql.pinnedResult", json!({"statement": 0}))
        .expect_err("the failed statement has no result");
    assert!(err.to_string().contains("produced no rows to pin"));

    let pinned = f
        .try_run("sql.pinnedResult", json!({}))
        .expect_err("no result");
    assert!(pinned.to_string().contains("nothing to pin"));

    let target = f
        .try_run("sql.pinnedResult", json!({"sql": "x"}))
        .expect_err("a non-result table is refused");
    assert!(target.to_string().contains("nothing to pin"));

    // Pin a real result, then try to overwrite the pinned tab's editor.
    query_tab(&mut f, "select id from orders");
    let out = f
        .try_run("sql.pinnedResult", json!({"statement": 0}))
        .expect("pin");
    let tab = out["tab"].as_u64().expect("tab") as usize;
    f.session.active_tab = Some(tab);
    let err = f
        .try_run("tab.setEditorText", json!({"sql": "delete from orders"}))
        .expect_err("a pinned tab is read-only");
    assert!(err.to_string().contains("read-only"));
}

#[test]
fn a_pinned_tab_round_trips_through_the_tab_snapshot() {
    let mut f = Fixture::new("pin-store");
    query_tab(&mut f, "select id, status from orders");
    let out = f
        .try_run("sql.pinnedResult", json!({"statement": 0}))
        .expect("pin");
    let tab = out["tab"].as_u64().expect("tab") as usize;
    f.run("state.persist", json!({}));

    let mut b = Session::new();
    b.run("state.restore", json!({})).expect("restore");
    let restored = b.tabs[tab]
        .pinned
        .as_ref()
        .expect("the pinned tab is back with its rows");
    assert_eq!(restored.result.row_count(), 2);
    assert_eq!(restored.statement, "select id, status from orders");
    assert_eq!(restored.at, 0);
    assert_eq!(b.tabs[tab].kind, TabKind::Pinned);
}
