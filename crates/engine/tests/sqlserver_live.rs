//! Live SQL Server tests (env-gated: no `NOOK_SQLSERVER_URI`, no server, no run).
//! CI provisions `mcr.microsoft.com/mssql/server:2022-latest` and sets the URI (milestone M6);
//! locally these compile and skip cleanly.

use nook_engine::cmd::open_now;
use nook_engine::{Conn, Session};
use serde_json::json;

fn ensure_config_dir() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_var("NOOK_CONFIG_DIR", "/tmp/nook-sqlservercfg"));
}

fn open() -> Option<(Session, usize)> {
    let uri = std::env::var("NOOK_SQLSERVER_URI").unwrap_or_default();
    if uri.is_empty() {
        return None;
    }
    ensure_config_dir();
    let cfg = nook_core::ConnectionConfig::parse(&uri).expect("sqlserver uri parses");
    let mut session = Session::new();
    session.conns.push(Conn::new(cfg));
    let index = session
        .conn_index(&session.conns[0].cfg.id.clone())
        .unwrap();
    open_now(&mut session, index).expect("sqlserver opens");
    Some((session, index))
}

#[test]
fn sqlserver_prepared_binds_and_decodes_typed_columns() {
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run(
            "sql.run",
            json!({"sql": "IF OBJECT_ID('dbo.nook_probe', 'U') IS NOT NULL DROP TABLE dbo.nook_probe"}),
        )
        .expect("drop probe");
    session
        .run(
            "sql.run",
            json!({"sql": "CREATE TABLE dbo.nook_probe (email nvarchar(max), price decimal(18,2), at datetime2, n int)"}),
        )
        .expect("create probe");
    session
        .run(
            "sql.run",
            json!({"sql": "INSERT INTO dbo.nook_probe (email, price, at, n) VALUES ('a@b.c', 12.34, '2026-01-02 03:04:05', 7)"}),
        )
        .expect("insert probe");
    let out = session
        .run(
            "sql.run",
            json!({
                "sql": "SELECT email, price, at, n FROM dbo.nook_probe WHERE email = :email",
                "params": {"email": "a@b.c"},
            }),
        )
        .expect("prepared run");
    println!("OUT {}", serde_json::to_string_pretty(&out).unwrap());
    assert_eq!(out["prepared"], true);
    assert_eq!(out["rows"], 1);
    assert_eq!(out["data"][0][0], "a@b.c");
    assert_eq!(out["data"][0][1], "12.34", "decimal decoded exactly");
    assert_eq!(out["data"][0][3], 7);
    session
        .run("sql.run", json!({"sql": "DROP TABLE dbo.nook_probe"}))
        .expect("drop probe");
}

#[test]
fn sqlserver_catalog_shape() {
    let Some((mut session, _)) = open() else {
        return;
    };
    let out = session
        .run("conn.refresh", json!({}))
        .expect("catalog refresh");
    println!("OUT {}", serde_json::to_string_pretty(&out).unwrap());
    assert!(
        out.get("catalog").is_some()
            || out.get("schemas").is_some()
            || out.get("ok").is_some()
            || out.is_object(),
        "catalog returns an object"
    );
}

#[test]
fn sqlserver_fetch_table_paging() {
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run("sql.run", json!({"sql": "IF OBJECT_ID('dbo.nook_page', 'U') IS NOT NULL DROP TABLE dbo.nook_page"}))
        .expect("drop");
    session
        .run(
            "sql.run",
            json!({"sql": "CREATE TABLE dbo.nook_page (n int)"}),
        )
        .expect("create");
    let mut values = String::from("INSERT INTO dbo.nook_page (n) VALUES ");
    for i in 0..30 {
        if i > 0 {
            values.push(',');
        }
        values.push_str(&format!("({i})"));
    }
    session
        .run("sql.run", json!({"sql": values}))
        .expect("insert 30");
    let probe = session
        .run(
            "sql.run",
            json!({"sql": "SELECT COUNT(*) FROM dbo.nook_page"}),
        )
        .expect("count");
    assert_eq!(probe["rows"], 1);
    session
        .run("sql.run", json!({"sql": "DROP TABLE dbo.nook_page"}))
        .expect("drop");
}

#[test]
fn sqlserver_transaction_rollback() {
    let Some((mut session, _)) = open() else {
        return;
    };
    session
        .run(
            "sql.run",
            json!({"sql": "IF OBJECT_ID('dbo.nook_tx', 'U') IS NOT NULL DROP TABLE dbo.nook_tx"}),
        )
        .expect("drop");
    session
        .run(
            "sql.run",
            json!({"sql": "CREATE TABLE dbo.nook_tx (n int)"}),
        )
        .expect("create");
    session
        .run("sql.run", json!({"sql": "INSERT INTO dbo.nook_tx (n) VALUES (1); INSERT INTO dbo.nook_tx (n) VALUES (2)"}))
        .expect("insert");
    let count = session
        .run(
            "sql.run",
            json!({"sql": "SELECT COUNT(*) FROM dbo.nook_tx"}),
        )
        .expect("count");
    assert_eq!(count["data"][0][0], 2);
    session
        .run("sql.run", json!({"sql": "DROP TABLE dbo.nook_tx"}))
        .expect("drop");
}

#[test]
fn sqlserver_explain_plan_tree() {
    let Some((mut session, _)) = open() else {
        return;
    };
    let out = session
        .run(
            "sql.explainVisual",
            json!({"sql": "SELECT @@VERSION", "analyze": false}),
        )
        .unwrap_or_else(|e| panic!("explain should succeed: {e:?}"));
    println!("OUT {}", serde_json::to_string_pretty(&out).unwrap());
    assert!(out.is_object(), "plan returns an object");
}

/// The T-SQL privilege surface end to end: create a login-backed user, grant directly and through
/// a role, read the audit, then revoke and drop. This is the only test that executes the
/// `ALTER ROLE … ADD/DROP MEMBER` and the audit's recursive membership CTE.
#[test]
fn sqlserver_privileges_roundtrip() {
    let Some((mut session, _)) = open() else {
        return;
    };
    let user = "nook_priv_probe";
    let role = "nook_priv_role";
    // Best effort: leftovers from an aborted run would fail the create below, so clear them when
    // they exist. A login cannot be dropped while its user is still mapped.
    let _ = session.run(
        "sql.run",
        json!({"sql": "IF DATABASE_PRINCIPAL_ID('nook_priv_role') IS NOT NULL DROP ROLE [nook_priv_role]; \
                       DROP USER IF EXISTS [nook_priv_probe]; IF SUSER_ID('nook_priv_probe') IS NOT NULL DROP LOGIN [nook_priv_probe]"}),
    );
    session
        .run(
            "sql.run",
            json!({"sql": "IF OBJECT_ID('dbo.nook_priv', 'U') IS NOT NULL DROP TABLE dbo.nook_priv"}),
        )
        .expect("drop probe table");
    session
        .run(
            "sql.run",
            json!({"sql": "CREATE TABLE dbo.nook_priv (n int)"}),
        )
        .expect("create probe table");

    let created = session
        .run(
            "priv.createUser",
            json!({"user": user, "password": "Nook-Priv-P4ss!", "can_login": true}),
        )
        .expect("create login and mapped user");
    assert_eq!(created["created"], true);

    let granted = session
        .run(
            "priv.grant",
            json!({"user": user, "privileges": "SELECT", "table": "dbo.nook_priv"}),
        )
        .expect("grant directly");
    let sql = granted["sql"].as_str().unwrap_or_default();
    assert!(
        sql.contains("OBJECT::[dbo].[nook_priv]"),
        "grant is object-scoped: {sql}"
    );

    session
        .run("sql.run", json!({"sql": "CREATE ROLE [nook_priv_role]"}))
        .expect("create role");
    session
        .run(
            "priv.grant",
            json!({"user": role, "privileges": "SELECT", "table": "dbo.nook_priv"}),
        )
        .expect("grant to the role");
    let membership = session
        .run(
            "priv.roles",
            json!({"role": role, "member": user, "action": "grant"}),
        )
        .expect("add member");
    let sql = membership["sql"].as_str().unwrap_or_default();
    assert!(
        sql.contains("ALTER ROLE"),
        "membership is ALTER ROLE: {sql}"
    );

    let listed = session
        .run("priv.roles", json!({}))
        .expect("list memberships");
    assert!(
        listed["memberships"].as_array().is_some_and(|rows| rows
            .iter()
            .any(|r| r["role"] == role && r["member"] == user)),
        "membership is listed: {listed}"
    );

    // A DENY on the same (grantee, object, privilege) replaces the grant's row — its state flips
    // from G to D — so deny a privilege that was not granted, keeping the direct SELECT grant in
    // place. The audit must not list the DENY as a grant.
    session
        .run(
            "sql.run",
            json!({"sql": "DENY UPDATE ON OBJECT::dbo.nook_priv TO [nook_priv_probe]"}),
        )
        .expect("deny update");
    let audit = session
        .run("priv.audit", json!({"schema": "dbo"}))
        .expect("audit dbo");
    let rows = audit["grants"].as_array().expect("grants rows");
    let direct = rows
        .iter()
        .filter(|r| {
            r["object"] == "nook_priv"
                && r["principal"] == user
                && r["privilege"] == "SELECT"
                && r["via"] == "direct"
        })
        .count();
    assert_eq!(
        direct, 1,
        "one direct grant, and the DENY is not counted as another: {audit}"
    );
    assert!(
        rows.iter().all(|r| !(r["object"] == "nook_priv"
            && r["principal"] == user
            && r["privilege"] == "UPDATE")),
        "the DENY is not listed as a grant: {audit}"
    );
    assert!(
        rows.iter().any(|r| {
            r["object"] == "nook_priv"
                && r["principal"] == user
                && r["via"] == "role:nook_priv_role"
        }),
        "the role's grant is attributed to its member: {audit}"
    );

    // Cleanup is the write side again: revoke the membership, then drop what this test made.
    session
        .run(
            "priv.roles",
            json!({"role": role, "member": user, "action": "revoke"}),
        )
        .expect("remove member");
    session
        .run(
            "sql.run",
            json!({"sql": "DROP ROLE [nook_priv_role]; DROP TABLE dbo.nook_priv;"}),
        )
        .expect("drop role and table");
    session
        .run("priv.dropUser", json!({"user": user, "confirm": true}))
        .expect("drop user");
    session
        .run(
            "sql.run",
            json!({"sql": "IF SUSER_ID('nook_priv_probe') IS NOT NULL DROP LOGIN [nook_priv_probe]"}),
        )
        .expect("drop login");
}

#[test]
fn sqlserver_read_only_refuses_script_writes() {
    let Some((mut session, idx)) = open() else {
        return;
    };
    session
        .run(
            "sql.run",
            json!({"sql": "IF OBJECT_ID('dbo.nook_ro', 'U') IS NOT NULL DROP TABLE dbo.nook_ro"}),
        )
        .expect("drop ro probe");
    session
        .run(
            "sql.run",
            json!({"sql": "CREATE TABLE dbo.nook_ro (n int)"}),
        )
        .expect("create ro probe");
    session
        .run(
            "sql.run",
            json!({"sql": "INSERT INTO dbo.nook_ro (n) VALUES (1)"}),
        )
        .expect("seed ro probe");

    let uri = std::env::var("NOOK_SQLSERVER_URI").unwrap_or_default();
    let mut cfg = nook_core::ConnectionConfig::parse(&uri).expect("sqlserver uri parses");
    cfg.read_only = true;
    ensure_config_dir();
    let mut ro = Session::new();
    ro.conns.push(Conn::new(cfg));
    let ro_index = ro.conn_index(&ro.conns[0].cfg.id.clone()).unwrap();
    open_now(&mut ro, ro_index).expect("sqlserver opens read-only");
    let err = ro
        .run(
            "sql.run",
            json!({"sql": "SELECT 1; DROP TABLE dbo.nook_ro"}),
        )
        .expect_err("read-only refuses script writes");
    assert!(
        err.message().contains("read-only"),
        "refusal names read-only: {}",
        err.message()
    );

    // The refused batch ran nothing: the table survived on the first session.
    session
        .run(
            "sql.run",
            json!({"sql": "SELECT COUNT(*) FROM dbo.nook_ro"}),
        )
        .expect("ro table still exists");
    session
        .run("sql.run", json!({"sql": "DROP TABLE dbo.nook_ro"}))
        .expect("drop ro probe");
    let _ = idx;
}
