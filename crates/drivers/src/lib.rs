#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]
//! L2: the database drivers. One trait, three servers, plus the data-movement jobs built on it.

pub(crate) mod asyncrt;
pub mod backup;
pub mod mongo;
pub mod mysql;
pub mod pg;
pub mod redis;
pub mod sqlite;
pub mod sqlserver;
pub mod transfer;
pub mod xlsx;

use nook_core::{quote_qualified, ConnectionConfig, Dialect, DriverKind, Error, Result, Value};
use nook_model::{Catalog, Column, DbProcess, DbUser, ResultSet, ServerInfo, Table};

/// Rows a single fetch may hold before the driver stops reading. Grid pages ask for far fewer.
pub const MAX_ROWS: usize = 50_000;

/// Everything Nook can ask of a database. Introspection methods default to "not supported here"
/// so a new driver only writes what it can actually do.
pub trait Driver: Send {
    fn kind(&self) -> DriverKind;
    /// `Some` for SQL drivers; `None` for non-SQL (Redis/MongoDB), so every SQL-generating
    /// default refuses instead of building statements against a non-SQL engine.
    fn dialect(&self) -> Option<Dialect>;
    /// Which database this session is pointed at right now.
    fn current_database(&self) -> Option<String>;
    fn server_info(&mut self) -> Result<ServerInfo>;

    /// Run one statement and return whatever it produced.
    fn run(&mut self, sql: &str, limit: usize) -> Result<ResultSet>;

    /// Run one statement with its values bound by the server, never interpolated.
    ///
    /// `sql` carries the driver's own placeholders (`?` for SQLite and MySQL, `$n` for Postgres) and
    /// `values` is what fills them, in order. A driver that cannot prepare refuses here rather than
    /// falling back to substitution: a silent fallback is the ceiling this seam exists to remove.
    fn run_prepared(&mut self, sql: &str, values: &[Value], limit: usize) -> Result<ResultSet> {
        let _ = (sql, values, limit);
        Err(Error::unsupported(
            "this driver cannot run prepared statements; bind the values into the SQL instead",
        ))
    }

    /// Run several statements, returning the last tabular result and every notice.
    fn run_script(&mut self, sql: &str, limit: usize) -> Result<ResultSet> {
        run_script_per_statement(self, sql, limit)
    }

    /// Apply grid edits as native commands, returning how many rows each write touched.
    ///
    /// This is the non-SQL twin of `run_prepared`: Redis and MongoDB have no statement to prepare,
    /// so a write is a command (`HSET`, `DEL`, `updateOne`, …). A driver that speaks SQL leaves
    /// this default alone; the engine only routes here when `dialect()` is `None`. A write that
    /// touches nothing must report `0` rather than succeed, which is what keeps a key that moved
    /// under the tab from becoming a silent no-op.
    fn apply_rows(&mut self, plan: &[nook_model::RowWrite]) -> Result<Vec<u64>> {
        let _ = plan;
        Err(Error::unsupported(
            "this driver writes with SQL; apply the edit as a statement instead",
        ))
    }

    /// The command each write would run, one line each, for the grid's pending-changes list — the
    /// non-SQL counterpart of the statement `plan_edits` shows. The default names the write without
    /// claiming a syntax it does not know.
    fn preview_rows(&self, plan: &[nook_model::RowWrite]) -> Vec<String> {
        plan.iter()
            .map(|w| {
                let verb = match w {
                    nook_model::RowWrite::Set { .. } => "set",
                    nook_model::RowWrite::Insert { .. } => "insert",
                    nook_model::RowWrite::Delete { .. } => "delete",
                };
                format!("{verb} {} {}", w.table(), w.key_label())
            })
            .collect()
    }

    /// A replayable script of one table's rows: RESP commands for Redis, `insertMany` documents for
    /// MongoDB. Built from the engine's own values, never from the grid's rendered cells, so a typed
    /// `_id` or a nested document survives the round trip.
    fn dump_rows(&mut self, _schema: Option<&str>, table: &str) -> Result<String> {
        Err(Error::unsupported(format!(
            "{} cannot dump '{table}' as commands",
            self.kind().label()
        )))
    }

    fn catalog(&mut self) -> Result<Catalog>;

    /// The server's own id for this session, for a cancellation issued from another connection.
    /// `None` when the engine has no such concept (SQLite) — and then `cancel` refuses rather than
    /// pretending it worked.
    fn backend_pid(&self) -> Option<u32> {
        None
    }

    /// Cancel whatever `backend_pid` names, from *this* connection. The caller dials a sibling for
    /// this, because the connection running the statement is busy running it.
    fn cancel(&mut self, _pid: u64) -> Result<()> {
        Err(Error::unsupported(format!(
            "{} cannot cancel a running statement from another session",
            self.kind().label()
        )))
    }

    /// How fine-grained `cancel` is, in the words the user sees. SQLite has no out-of-band cancel at
    /// all, so it stops between pages and says exactly that instead of claiming a stop.
    fn cancel_granularity(&self) -> &'static str {
        "at the next page boundary"
    }

    /// Run one statement, handing rows to `sink` a page at a time.
    ///
    /// `sink` returns whether to keep going, which is how a cancel is honoured between pages. The
    /// default has no true streaming — it runs the statement whole and then hands the rows over in
    /// pages, which is what makes the live row count move. Drivers whose reader can pause override
    /// this (SQLite does, and that is where its page-boundary cancel comes from).
    fn run_stream(
        &mut self,
        sql: &str,
        limit: usize,
        page_rows: usize,
        sink: &mut dyn FnMut(ResultSet) -> bool,
    ) -> Result<ResultSet> {
        let rs = self.run(sql, limit)?;
        let page_rows = page_rows.clamp(1, limit.max(1));
        if rs.rows.is_empty() {
            return Ok(rs);
        }
        let total = rs.rows.len();
        let mut start = 0;
        while start < total {
            let end = (start + page_rows).min(total);
            let page = ResultSet {
                columns: rs.columns.clone(),
                column_types: rs.column_types.clone(),
                rows: rs.rows[start..end].to_vec(),
                affected: 0,
                last_insert_id: None,
                elapsed_ms: 0.0,
                notices: Vec::new(),
                truncated: end == total && rs.truncated,
            };
            start = end;
            if !sink(page) {
                break;
            }
        }
        Ok(rs)
    }

    /// Page of a table, ordered and filtered by the grid.
    fn fetch_table(
        &mut self,
        schema: Option<&str>,
        table: &str,
        limit: usize,
        offset: usize,
        order_by: Option<&str>,
        filter: Option<&str>,
    ) -> Result<ResultSet> {
        let dialect = self.dialect().ok_or_else(|| {
            Error::unsupported(format!(
                "{} does not speak SQL — page rows from its console instead",
                self.kind().label()
            ))
        })?;
        let mut sql = format!("SELECT * FROM {}", quote_qualified(schema, table, dialect));
        if let Some(f) = filter {
            if !f.trim().is_empty() {
                sql.push_str(&format!(" WHERE {}", f.trim()));
            }
        }
        if let Some(o) = order_by {
            if !o.trim().is_empty() {
                sql.push_str(&format!(" ORDER BY {}", o.trim()));
            }
        }
        sql.push_str(&format!(" LIMIT {limit} OFFSET {offset}"));
        self.run(&sql, limit)
    }

    /// Approximate row count for the status bar; drivers override with something cheap.
    fn count_rows(&mut self, schema: Option<&str>, table: &str) -> Result<u64> {
        let dialect = self.dialect().ok_or_else(|| {
            Error::unsupported(format!(
                "{} does not speak SQL — count from its console instead",
                self.kind().label()
            ))
        })?;
        let sql = format!(
            "SELECT COUNT(*) FROM {}",
            quote_qualified(schema, table, dialect)
        );
        let rs = self.run(&sql, 1)?;
        Ok(rs
            .rows
            .first()
            .and_then(|r| r.first())
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            .max(0) as u64)
    }

    /// The `CREATE` statement behind a table, straight from the server.
    fn table_ddl(&mut self, schema: Option<&str>, table: &str) -> Result<String> {
        let dialect = self.dialect().ok_or_else(|| {
            Error::unsupported(format!(
                "{} does not speak SQL — it has no DDL to show",
                self.kind().label()
            ))
        })?;
        let qualified = quote_qualified(schema, table, dialect);
        Err(Error::unsupported(format!(
            "{} cannot show DDL for {qualified}",
            self.kind().label()
        )))
    }

    /// Rebuild a table with new column definitions, for schema changes the server cannot ALTER in
    /// place. The statements run in order, inside one transaction. SQLite is the engine that needs
    /// it (a primary key cannot be added in place); the SQL engines answer through `ALTER TABLE`.
    fn rebuild_table(
        &mut self,
        _schema: Option<&str>,
        _table: &Table,
        _new_columns: &[Column],
    ) -> Result<Vec<String>> {
        Err(Error::unsupported(format!(
            "{} does not need a table rebuild",
            self.kind().label()
        )))
    }

    fn databases(&mut self) -> Result<Vec<String>> {
        Err(Error::unsupported(format!(
            "{} has no database list",
            self.kind().label()
        )))
    }

    fn use_database(&mut self, database: &str) -> Result<()> {
        Err(Error::unsupported(format!(
            "{} cannot switch database to {database}",
            self.kind().label()
        )))
    }

    // ---- server monitor ----

    fn processes(&mut self) -> Result<Vec<DbProcess>> {
        Err(Error::unsupported(format!(
            "{} has no process list",
            self.kind().label()
        )))
    }

    fn kill_process(&mut self, id: &str) -> Result<()> {
        Err(Error::unsupported(format!(
            "{} cannot kill session {id}",
            self.kind().label()
        )))
    }

    fn variables(&mut self) -> Result<Vec<(String, String)>> {
        Err(Error::unsupported(format!(
            "{} has no server variables",
            self.kind().label()
        )))
    }

    fn status(&mut self) -> Result<Vec<(String, String)>> {
        Err(Error::unsupported(format!(
            "{} has no server status",
            self.kind().label()
        )))
    }

    // ---- privileges ----

    fn users(&mut self) -> Result<Vec<DbUser>> {
        Err(Error::unsupported(format!(
            "{} file databases have no users",
            self.kind().label()
        )))
    }

    fn grants(&mut self, user: &DbUser) -> Result<Vec<String>> {
        Err(Error::unsupported(format!(
            "{} cannot list grants for {}",
            self.kind().label(),
            user.display()
        )))
    }

    fn explain(&mut self, sql: &str) -> Result<ResultSet> {
        if self.dialect().is_none() {
            return Err(Error::unsupported(format!(
                "{} does not speak SQL — there is no EXPLAIN",
                self.kind().label()
            )));
        }
        self.run(&format!("EXPLAIN {sql}"), 1000)
    }

    /// The plan as a tree, normalised.
    ///
    /// Each engine can describe a plan structurally — Postgres and MySQL as JSON, SQLite as a flat
    /// list with parent ids. Where an engine cannot, this falls back to the text `explain` returns,
    /// as one node: a plan drawn as a single box is honest, a plan guessed from text is not.
    fn explain_plan(&mut self, sql: &str, analyze: bool) -> Result<nook_model::plan::Plan> {
        let _ = analyze;
        let rs = self.explain(sql)?;
        let text = rs
            .rows
            .iter()
            .map(|r| r.iter().map(|v| v.display()).collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(nook_model::plan::Plan::single("PLAN", &text))
    }

    // ---- transactions ----

    fn begin(&mut self) -> Result<()> {
        if self.dialect().is_none() {
            return Err(Error::unsupported(format!(
                "{} has no transactions",
                self.kind().label()
            )));
        }
        self.run("BEGIN", 0).map(|_| ())
    }
    fn commit(&mut self) -> Result<()> {
        if self.dialect().is_none() {
            return Err(Error::unsupported(format!(
                "{} has no transactions",
                self.kind().label()
            )));
        }
        self.run("COMMIT", 0).map(|_| ())
    }
    fn rollback(&mut self) -> Result<()> {
        if self.dialect().is_none() {
            return Err(Error::unsupported(format!(
                "{} has no transactions",
                self.kind().label()
            )));
        }
        self.run("ROLLBACK", 0).map(|_| ())
    }
    fn in_transaction(&self) -> bool {
        false
    }

    /// Drop the connection, best effort.
    fn close(&mut self) {}
}

/// Open a connection for the profile. Enterprise kinds are catalogued but not implemented.
pub fn open(cfg: &ConnectionConfig) -> Result<Box<dyn Driver>> {
    match cfg.kind {
        DriverKind::Sqlite => Ok(Box::new(sqlite::Sqlite::open(cfg)?)),
        DriverKind::Postgres => Ok(Box::new(pg::Postgres::open(cfg)?)),
        DriverKind::MySql | DriverKind::MariaDb => Ok(Box::new(mysql::MySql::open(cfg)?)),
        DriverKind::SqlServer => Ok(Box::new(sqlserver::Sqlserver::open(cfg)?)),
        DriverKind::Redis => Ok(Box::new(redis::Redis::open(cfg)?)),
        DriverKind::Mongo => Ok(Box::new(mongo::Mongo::open(cfg)?)),
        other => Err(Error::unsupported(format!(
            "{} connections are listed in the catalog but not implemented yet",
            other.label()
        ))),
    }
}

/// A bare `GO` alone on its line is the client's batch separator (SSMS, sqlcmd): the server never
/// sees it, so it ends the statement instead of becoming part of it.
///
/// `current` is the statement text so far and `word` the word just finished; the caller guarantees
/// both are outside strings and comments.
fn is_batch_go(current: &str, word: &str) -> bool {
    let tail = current.get(current.len().saturating_sub(2)..).unwrap_or("");
    if !word.eq_ignore_ascii_case("go") || !tail.eq_ignore_ascii_case("go") {
        return false;
    }
    current[..current.len() - 2]
        .rsplit('\n')
        .next()
        .is_some_and(|line| line.trim().is_empty())
}

/// Split a script into single statements, respecting quotes, dollar quoting and comments.
/// One place does this so the editor, the CLI, the importer and the dump restorer all agree.
pub fn split_script(sql: &str) -> Vec<String> {
    let bytes: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut current = String::new();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut dollar_tag: Option<String> = None;
    // SQLite trigger bodies: `CREATE TRIGGER … BEGIN …; END;`. A `;` inside the body must not
    // split, so depth counts unquoted `BEGIN` words. A `BEGIN` that *starts* a statement is the
    // transaction keyword and closes itself at the following `;` — depth is reset for those.
    let mut begin_depth: usize = 0;
    let mut word: String = String::new();
    let mut at_statement_start = true;
    while i < bytes.len() {
        let c = bytes[i];
        let next = bytes.get(i + 1).copied().unwrap_or('\0');
        if in_line_comment {
            current.push(c);
            if c == '\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            current.push(c);
            if c == '*' && next == '/' {
                current.push(next);
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(tag) = dollar_tag.clone() {
            if c == '$' {
                let rest: String = bytes[i..].iter().take(tag.len() + 2).collect();
                if rest.starts_with(&tag) {
                    for _ in 0..tag.len() {
                        current.push(bytes.get(i).copied().unwrap_or(' '));
                        i += 1;
                    }
                    dollar_tag = None;
                    continue;
                }
            }
            current.push(c);
            i += 1;
            continue;
        }
        if in_single {
            current.push(c);
            if c == '\'' {
                if next == '\'' {
                    current.push(next);
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            current.push(c);
            if c == '"' {
                if next == '"' {
                    current.push(next);
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        match c {
            '\'' => {
                in_single = true;
                current.push(c);
            }
            '"' => {
                in_double = true;
                current.push(c);
            }
            '-' if next == '-' => {
                in_line_comment = true;
                current.push(c);
                current.push(next);
                i += 2;
                continue;
            }
            '/' if next == '*' => {
                in_block_comment = true;
                current.push(c);
                current.push(next);
                i += 2;
                continue;
            }
            '$' => {
                // Dollar-quoted string: $$…$$ or $tag$…$tag$
                let mut j = i + 1;
                let mut tag = String::from("$");
                while j < bytes.len() && (bytes[j].is_alphanumeric() || bytes[j] == '_') {
                    tag.push(bytes[j]);
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == '$' {
                    tag.push('$');
                    dollar_tag = Some(tag.clone());
                    current.push_str(&tag);
                    i = j + 1;
                    continue;
                }
                current.push(c);
            }
            ';' => {
                // A transaction `BEGIN …;` closes itself: its depth is not a trigger body.
                if begin_depth == 1 && word.trim().eq_ignore_ascii_case("begin") {
                    begin_depth = 0;
                }
                // `END;` may butt against the semicolon with no whitespace between.
                if word.eq_ignore_ascii_case("end") && begin_depth > 0 {
                    begin_depth -= 1;
                }
                if begin_depth == 0 {
                    let trimmed = current.trim();
                    if !trimmed.is_empty() && !is_comment_only(trimmed) {
                        out.push(format!("{trimmed};"));
                    }
                    current.clear();
                    word.clear();
                    at_statement_start = true;
                } else {
                    current.push(c);
                    word.clear();
                }
            }
            c if c.is_alphanumeric() || c == '_' => {
                word.push(c);
                current.push(c);
            }
            c if c.is_whitespace() => {
                // A `GO` alone on its line ends the batch (SSMS/sqlcmd syntax; T-SQL has no GO
                // keyword). Checked before the BEGIN/CASE depth bookkeeping: it is a boundary.
                if is_batch_go(&current, &word) && begin_depth == 0 {
                    current.truncate(current.len() - 2);
                    let trimmed = current.trim();
                    if !trimmed.is_empty() && !is_comment_only(trimmed) {
                        out.push(format!("{trimmed};"));
                    }
                    current.clear();
                    word.clear();
                    at_statement_start = true;
                    i += 1;
                    continue;
                }
                // A `BEGIN` that starts its statement is the transaction keyword; a `BEGIN`
                // anywhere else opens (or nests) a trigger body. `CASE` opens a balanced block
                // that its `END` closes, so it must count as a depth opener too — otherwise the
                // body's `END` is consumed by the CASE and the split lands early.
                if word.eq_ignore_ascii_case("begin") {
                    if at_statement_start && begin_depth == 0 {
                        // stays the transaction keyword: not counted
                    } else {
                        begin_depth += 1;
                    }
                } else if word.eq_ignore_ascii_case("case") && begin_depth > 0 {
                    begin_depth += 1;
                } else if word.eq_ignore_ascii_case("end") && begin_depth > 0 {
                    begin_depth -= 1;
                }
                // Leading whitespace between statements must not end the "statement start"
                // window — only a word does. `;` resets it, `word` tracking decides the rest.
                if !word.is_empty() {
                    at_statement_start = false;
                }
                word.clear();
                current.push(c);
            }
            _ => {
                // `GO` followed directly by punctuation (a rare `GO)`, `GO,`) still ends the batch
                // here, before the word is dropped with the punctuation.
                if is_batch_go(&current, &word) && begin_depth == 0 {
                    current.truncate(current.len() - 2);
                    let trimmed = current.trim();
                    if !trimmed.is_empty() && !is_comment_only(trimmed) {
                        out.push(format!("{trimmed};"));
                    }
                    current.clear();
                    word.clear();
                    at_statement_start = true;
                }
                // `END)` / `END,` / `END…` — the word is followed by punctuation, and this arm
                // must still pop the depth before the word is dropped.
                if word.eq_ignore_ascii_case("end") && begin_depth > 0 {
                    begin_depth -= 1;
                }
                word.clear();
                current.push(c);
            }
        }
        i += 1;
    }
    if is_batch_go(&current, &word) && begin_depth == 0 {
        current.truncate(current.len() - 2);
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() && !is_comment_only(trimmed) {
        out.push(trimmed.to_string());
    }
    out
}

/// A dump script carries `-- comment` lines between statements; replaying those is an error in
/// every engine, so they are dropped here.
fn is_comment_only(sql: &str) -> bool {
    let mut rest = sql;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("--") {
            match after.split_once('\n') {
                Some((_, tail)) => rest = tail,
                None => return true,
            }
            continue;
        }
        if let Some(after) = rest.strip_prefix("/*") {
            match after.split_once("*/") {
                Some((_, tail)) => rest = tail,
                None => return true,
            }
            continue;
        }
        return rest.is_empty();
    }
}

/// The default `run_script` body as a free function, for drivers that override
/// `run_script` (e.g. the TDS batch path) but must not bypass the per-statement
/// read-only guard the default loop applies via `run`.
pub(crate) fn run_script_per_statement<D: Driver + ?Sized>(
    d: &mut D,
    sql: &str,
    limit: usize,
) -> Result<ResultSet> {
    let mut last = ResultSet::default();
    for stmt in crate::split_script(sql) {
        let rs = d.run(&stmt, limit)?;
        if rs.is_tabular() || last.columns.is_empty() {
            last.notices.extend(rs.notices.clone());
            let notices = std::mem::take(&mut last.notices);
            last = rs;
            last.notices.extend(notices);
        } else {
            last.affected += rs.affected;
            last.notices.extend(rs.notices);
        }
    }
    Ok(last)
}

/// Refuse a write on a profile marked read-only, before it reaches the server.
/// Head check, not a parser: leading comments are stripped so they cannot hide the write
/// verb, but a CTE write (`WITH … DELETE`) is out of reach either way.
pub(crate) fn guard_read_only(read_only: bool, sql: &str) -> Result<()> {
    if !read_only {
        return Ok(());
    }
    let head = statement_head(sql);
    let lower = head.to_ascii_lowercase();
    let writes = lower.starts_with("insert")
        || lower.starts_with("update")
        || lower.starts_with("delete")
        || lower.starts_with("drop")
        || lower.starts_with("create")
        || lower.starts_with("alter")
        || lower.starts_with("truncate")
        || lower.starts_with("grant")
        || lower.starts_with("revoke")
        || lower.starts_with("comment")
        || lower.starts_with("call")
        || lower.starts_with("do")
        || lower.starts_with("kill")
        || lower.starts_with("use ");
    if writes {
        return Err(Error::query(format!(
            "connection is read-only; refused: {}",
            if head.len() > 80 { &head[..80] } else { head }
        )));
    }
    Ok(())
}

/// The statement text after leading whitespace and `--`/`/* */` comments, first line.
/// `split_script` keeps comments attached to the statement that follows, so the guard must
/// look past them or `-- note\nDROP TABLE t` reads as a comment and passes.
fn statement_head(sql: &str) -> &str {
    let mut rest = sql.trim_start();
    loop {
        // `--` everywhere, `#` in MySQL/MariaDB. No valid statement starts with either, so a
        // leading one can only be a comment.
        if let Some(after) = rest.strip_prefix("--").or_else(|| rest.strip_prefix("#")) {
            match after.split_once('\n') {
                Some((_, tail)) => rest = tail.trim_start(),
                None => return "",
            }
            continue;
        }
        if let Some(after) = rest.strip_prefix("/*") {
            // Block comments nest in PostgreSQL and T-SQL: the first `*/` does not end the
            // comment there, so stopping at it would judge text the server never runs.
            let bytes = after.as_bytes();
            let mut depth = 1usize;
            let mut i = 0usize;
            while i + 1 < bytes.len() {
                match &bytes[i..i + 2] {
                    b"/*" => {
                        depth += 1;
                        i += 2;
                    }
                    b"*/" => {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            rest = after[i..].trim_start();
                            break;
                        }
                    }
                    _ => i += 1,
                }
            }
            if depth != 0 {
                return "";
            }
            continue;
        }
        return rest.lines().next().unwrap_or("").trim();
    }
}

/// Host/port/database summary used in messages and the title bar.
pub fn describe_target(cfg: &ConnectionConfig) -> String {
    match cfg.kind {
        DriverKind::Sqlite => cfg.file.clone(),
        _ => format!("{}@{}:{}/{}", cfg.user, cfg.host, cfg.port, cfg.database),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_statements_around_strings_comments_and_dollars() {
        let script = "SELECT ';' AS a;\n-- not a split;\nSELECT 2;\n/* x; y */ SELECT 3;";
        let parts = split_script(script);
        assert_eq!(parts.len(), 3, "{parts:?}");
        assert!(parts[0].contains("';'"));
        assert!(parts[2].contains("SELECT 3"));
        // A comment stays attached to the statement after it, so nothing is lost on replay.
        assert!(parts[1].contains("-- not a split"));
    }

    #[test]
    fn dollar_quoted_bodies_stay_intact() {
        let sql = "CREATE FUNCTION f() RETURNS int AS $$ BEGIN; RETURN 1; END; $$ LANGUAGE plpgsql;\nSELECT 1;";
        let parts = split_script(sql);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(parts[0].contains("RETURN 1; END;"));
    }

    /// SQLite trigger bodies are `BEGIN … END;` with semicolons inside — the same shape a
    /// rebuild plan re-emits from sqlite_master. Splitting at the body semicolons produces
    /// fragments the engine rejects.
    #[test]
    fn trigger_bodies_stay_intact() {
        let sql = "CREATE TRIGGER t AFTER UPDATE ON posts BEGIN UPDATE posts SET title = title WHERE id = NEW.id; END;\nSELECT 1;";
        let parts = split_script(sql);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(
            parts[0].contains("WHERE id = NEW.id; END;"),
            "the trigger body must survive as one statement: {parts:?}"
        );
    }

    /// `BEGIN IMMEDIATE;` starts a statement, so it is the transaction keyword, not a trigger
    /// body: it must close at its own semicolon and every statement after it must split normally.
    #[test]
    fn transaction_begin_immediate_closes_at_its_semicolon() {
        let sql = "BEGIN IMMEDIATE;\nSELECT 1;\nSELECT 2;\nCOMMIT;";
        let parts = split_script(sql);
        assert_eq!(parts.len(), 4, "{parts:?}");
        assert!(parts[0].contains("BEGIN IMMEDIATE"));
        // The same with the BEGIN mid-script: leading whitespace/newline after a prior `;` must
        // not hide the statement start from the keyword check.
        let mid = "SELECT 0;\nBEGIN IMMEDIATE;\nSELECT 1;\nCOMMIT;";
        let parts = split_script(mid);
        assert_eq!(parts.len(), 4, "{parts:?}");
        assert!(parts[1].contains("BEGIN IMMEDIATE"));
    }

    /// `CASE … END` inside a trigger body must not close the body early: the body's own END is
    /// what ends it.
    #[test]
    fn case_end_inside_a_trigger_body_does_not_close_it() {
        let sql = "CREATE TRIGGER t AFTER UPDATE ON posts BEGIN UPDATE posts SET title = CASE WHEN NEW.id > 1 THEN 'a' ELSE 'b' END WHERE id = NEW.id; END;\nSELECT 1;";
        let parts = split_script(sql);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(
            parts[0].contains("WHEN NEW.id > 1") && parts[0].trim_end().ends_with("END;"),
            "the trigger body stays one statement: {parts:?}"
        );
    }

    /// `END` followed by punctuation — `END)` from a CASE in a parenthesised expression, or
    /// `END,` — must still pop the depth: the `_` arm sees the word and must not drop it.
    #[test]
    fn end_before_punctuation_still_closes_its_block() {
        let sql = "SELECT 0;\nCREATE TRIGGER t AFTER UPDATE ON posts BEGIN UPDATE posts SET total = (CASE WHEN NEW.id > 1 THEN 1 ELSE 2 END) + 1; END;\nSELECT 1;";
        let parts = split_script(sql);
        assert_eq!(parts.len(), 3, "{parts:?}");
        assert!(
            parts[1].contains("END) + 1; END;"),
            "the body with END) stays one statement: {parts:?}"
        );
        assert_eq!(
            parts[2], "SELECT 1;",
            "statements after the trigger split normally"
        );
    }

    #[test]
    fn comment_only_chunks_are_dropped() {
        assert!(split_script("-- just a note\n").is_empty());
        assert!(split_script("/* block */").is_empty());
        assert_eq!(split_script("select 1; -- trailing note").len(), 1);
    }

    #[test]
    fn empty_and_whitespace_scripts_produce_nothing() {
        assert!(split_script("   \n\t ").is_empty());
        assert!(split_script(";;").is_empty());
        assert_eq!(split_script("select 1").len(), 1);
    }

    #[test]
    fn unterminated_quote_does_not_hang_or_panic() {
        let parts = split_script("SELECT 'unterminated");
        assert_eq!(parts.len(), 1);
    }

    /// `GO` on its own line is the client batch separator, not SQL: it splits there and never
    /// reaches the server, while a `GO` inside a string or mid-line stays text.
    #[test]
    fn go_on_its_own_line_splits_batches() {
        let parts = split_script("SELECT 1\nGO\nSELECT 2\ngo\n");
        assert_eq!(parts, vec!["SELECT 1;", "SELECT 2;"]);

        let parts = split_script("  go  \nSELECT 'GO' AS x");
        assert_eq!(parts, vec!["SELECT 'GO' AS x"]);

        let parts = split_script("SELECT 1 GO SELECT 2");
        assert_eq!(parts.len(), 1, "{parts:?}");

        let parts = split_script("SELECT 'a\nGO\nb' AS x");
        assert_eq!(parts.len(), 1, "{parts:?}");
    }

    #[test]
    fn read_only_guard_strips_leading_comments() {
        let err = guard_read_only(true, "-- note\nDROP TABLE t").expect_err("drop is refused");
        assert!(err.message().contains("read-only"), "{}", err.message());
        let err = guard_read_only(true, "/* note */ INSERT INTO t VALUES (1)")
            .expect_err("insert is refused");
        assert!(err.message().contains("read-only"), "{}", err.message());
        guard_read_only(true, "-- note\nSELECT 1").expect("select is allowed");
        let err = guard_read_only(true, "# note\nDROP TABLE t").expect_err("# comment is stripped");
        assert!(err.message().contains("read-only"), "{}", err.message());
        // Block comments nest in PostgreSQL and T-SQL: the inner `*/` does not end the comment,
        // so the write behind the real terminator must still be seen.
        let err = guard_read_only(true, "/* a /* b */ SELECT 1\n */ DROP TABLE t")
            .expect_err("a nested comment cannot hide a drop");
        assert!(err.message().contains("read-only"), "{}", err.message());
        guard_read_only(true, "/* a /* b */ */ SELECT 1")
            .expect("a closed nested comment is allowed");
        // The per-statement path the read-only script route takes: split, then guard each.
        let refused = split_script("SELECT 1; DROP TABLE t")
            .iter()
            .any(|stmt| guard_read_only(true, stmt).is_err());
        assert!(refused, "the split batch is refused");
    }
}
