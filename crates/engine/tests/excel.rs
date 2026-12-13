//! Excel import and export against a real `.xlsx` file: `tools.importExcel` lands rows from the
//! first sheet, `tools.exportExcel` writes a file calamine can read back. Both ends assert the
//! stored rows themselves, not just the command's reply.

use nook_engine::cmd::open_now;
use nook_engine::{Conn, Session};
use serde_json::json;

struct Fixture {
    session: Session,
    conn: String,
    dir: std::path::PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        let dir = std::env::temp_dir().join("nook-excel");
        let _ = std::fs::create_dir_all(&dir);
        std::env::set_var("NOOK_CONFIG_DIR", dir.join("config"));
        let db = dir.join(format!("{tag}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);

        let cfg = nook_core::ConnectionConfig::parse(&format!("sqlite:{}", db.display()))
            .expect("a sqlite URI parses");
        let conn = cfg.id.clone();
        let mut session = Session::new();
        session.conns.push(Conn::new(cfg));
        let index = session
            .conn_index(&conn)
            .expect("the connection is registered");
        open_now(&mut session, index).expect("sqlite opens");
        Fixture { session, conn, dir }
    }

    fn rows(&mut self, sql: &str) -> Vec<Vec<serde_json::Value>> {
        let out = self
            .session
            .run("sql.run", json!({"sql": sql, "conn": self.conn}))
            .expect("query");
        out["data"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .map(|r| r.as_array().cloned().unwrap_or_default())
                    .collect()
            })
            .unwrap_or_default()
    }
}

const DETAIL: &str = "select order_id, amount, note from fixture_orders order by row_no";
const TOTAL: &str = "select count(*) as order_count, sum(amount) as net_amount, +                    sum(amount < 0) as credits from fixture_orders";

fn orders(f: &mut Fixture) {
    f.create(
        "create table fixture_orders (row_no integer primary key, order_id text, amount real, note text);
         insert into fixture_orders values (1, '0007', 30.25, '  Tea & <co>  '),
         (2, '0010', -5.75, null), (3, '0100', 0.0, '=1+1')",
    );
}

#[test]
fn export_excel_combines_ordered_results_and_replaces_a_finished_workbook() {
    let mut f = Fixture::new("multi-export");
    orders(&mut f);
    let output = f.dir.join("fixture-two-sheets.xlsx");
    let legacy = f
        .session
        .run(
            "tools.exportExcel",
            json!({"conn": f.conn, "sql": DETAIL, "path": output}),
        )
        .expect("legacy export");
    assert_eq!(legacy, json!({"path": output, "rows": 3, "format": "xlsx"}));
    let legacy_file = std::fs::read(&output).expect("legacy workbook");
    let report = f.session.run(
        "tools.exportExcel",
        json!({
            "conn": f.conn,
            "path": output,
            "sheets": [{"name": "Order Detail", "sql": DETAIL}, {"name": "Totals & Credits", "sql": TOTAL}]
        }),
    ).expect("multi-sheet export");
    assert_eq!(
        report,
        json!({
            "path": output,
            "rows": 4,
            "format": "xlsx",
            "sheets": [{"name": "Order Detail", "rows": 3}, {"name": "Totals & Credits", "rows": 1}]
        })
    );
    let detail = nook_drivers::xlsx::read_rows(&output).expect("read first sheet");
    assert_eq!(
        detail,
        vec![
            vec!["order_id", "amount", "note"],
            vec!["0007", "30.25", "  Tea & <co>  "],
            vec!["0010", "-5.75", ""],
            vec!["0100", "0.0", "=1+1"]
        ]
    );
    assert_ne!(
        std::fs::read(&output).expect("replacement workbook"),
        legacy_file
    );
}

#[test]
fn late_excel_query_failure_keeps_a_previous_workbook_and_leaves_no_new_one() {
    let mut f = Fixture::new("failed-export");
    orders(&mut f);
    let existing = f.dir.join("fixture-previous.xlsx");
    let missing = f
        .dir
        .join(format!("fixture-failed-{}.xlsx", std::process::id()));
    f.session
        .run(
            "tools.exportExcel",
            json!({"conn": f.conn, "sql": DETAIL, "path": existing}),
        )
        .expect("create the prior workbook");
    let before = std::fs::read(&existing).expect("prior workbook");
    for path in [&existing, &missing] {
        let error = f
            .session
            .run(
                "tools.exportExcel",
                json!({"conn": f.conn, "path": path, "sheets": [
                    {"name": "Detail", "sql": DETAIL},
                    {"name": "Missing", "sql": "select value from missing_fixture"}
                ]}),
            )
            .expect_err("second query fails");
        assert!(error.message().contains("missing_fixture"), "{error}");
    }
    assert_eq!(
        std::fs::read(&existing).expect("prior workbook survived"),
        before
    );
    assert!(!missing.exists());
}

#[test]
fn invalid_excel_modes_names_scripts_and_truncation_publish_no_workbook() {
    let mut f = Fixture::new("invalid-export");
    orders(&mut f);
    let output = f
        .dir
        .join(format!("fixture-invalid-{}.xlsx", std::process::id()));
    for mut params in [
        json!({"sheets": []}),
        json!({"sheets": [{"name": "A", "sql": false}]}),
        json!({"sql": DETAIL, "sheets": [{"name": "A", "sql": DETAIL}]}),
        json!({"sheets": [{"name": "A", "sql": DETAIL}, {"name": "a", "sql": TOTAL}]}),
        json!({"sheets": [{"name": "bad/name", "sql": DETAIL}]}),
        json!({"sheets": [{"name": "Two statements", "sql": "select 1; select 2"}]}),
        json!({"sheets": [{"name": "No result", "sql": "create table temporary_fixture (n integer)"}]}),
    ] {
        params["conn"] = json!(f.conn);
        params["path"] = json!(output);
        f.session
            .run("tools.exportExcel", params)
            .expect_err("invalid export");
        assert!(!output.exists());
    }
    f.session.settings.max_rows = 1;
    f.session
        .run(
            "tools.exportExcel",
            json!({"conn": f.conn, "path": output, "sheets": [{"name": "Detail", "sql": DETAIL}]}),
        )
        .expect_err("truncated query cannot publish a workbook");
    assert!(!output.exists());

    let report = f
        .session
        .run(
            "tools.exportExcel",
            json!({"conn": f.conn, "path": output, "sheets": [
                {"name": "No matches", "sql": "select order_id from fixture_orders where 1 = 0"}
            ]}),
        )
        .expect("a query with headers and no rows still exports");
    assert_eq!(report["rows"], 0);
    assert_eq!(
        nook_drivers::xlsx::read_rows(&output).expect("header only"),
        vec![vec!["order_id"]]
    );
}

#[test]
fn import_excel_lands_rows_and_respects_column_mapping() {
    let mut f = Fixture::new("import");
    let source = f.dir.join("users.xlsx");
    nook_drivers::xlsx::write_rows(
        &source,
        &[
            vec!["id".into(), "email".into()],
            vec!["1".into(), "ann@example.com".into()],
            vec!["2".into(), "bob@example.com".into()],
        ],
    )
    .expect("write source workbook");

    let out = f
        .session
        .run(
            "tools.importExcel",
            json!({"path": source.display().to_string(), "table": "users", "conn": f.conn}),
        )
        .expect("import");
    assert_eq!(out["inserted"], 2);
    assert_eq!(out["format"], "xlsx");

    let rows = f.rows("select id, email from users order by id");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][1], "ann@example.com");
    assert_eq!(rows[1][1], "bob@example.com");

    // A target with differently ordered columns still lands the values by name.
    f.create("create table mirror (email text, id integer)");
    let mapped = f
        .session
        .run(
            "tools.importExcel",
            json!({
                "path": source.display().to_string(),
                "table": "mirror",
                "conn": f.conn,
                "columnMapping": ["id=id", "email=email"]
            }),
        )
        .expect("mapped import");
    assert_eq!(mapped["inserted"], 2);
    let rows = f.rows("select email from mirror where id = 1");
    assert_eq!(rows[0][0], "ann@example.com");
}

#[test]
fn export_excel_writes_a_file_that_reads_back() {
    let mut f = Fixture::new("export");
    f.create("create table t (id integer, name text)");
    f.session
        .run(
            "sql.run",
            json!({"sql": "insert into t values (1,'Ann'),(2,'Bob & <Co>'),(3,NULL)" , "conn": f.conn}),
        )
        .expect("seed");
    // NULL must export as an empty cell, not the grid's "NULL" placeholder.

    let target = f.dir.join("exported.xlsx");
    let out = f
        .session
        .run(
            "tools.exportExcel",
            json!({"sql": "select id, name from t order by id", "path": target.display().to_string(), "conn": f.conn}),
        )
        .expect("export");
    assert_eq!(out["rows"], 3);
    assert_eq!(out["format"], "xlsx");

    let read_back = nook_drivers::xlsx::read_rows(&target).expect("the export reads back");
    assert_eq!(
        read_back,
        vec![
            vec!["id".to_string(), "name".to_string()],
            vec!["1".to_string(), "Ann".to_string()],
            vec!["2".to_string(), "Bob & <Co>".to_string()],
            vec!["3".to_string(), String::new()],
        ]
    );
}

impl Fixture {
    fn create(&mut self, ddl: &str) {
        self.session
            .run("sql.run", json!({"sql": ddl, "conn": self.conn}))
            .expect("create table");
    }
}
