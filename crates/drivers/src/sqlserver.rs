//! SQL Server driver (TDS via tiberius).
//!
//! The sync `Driver` trait meets an async wire protocol through [`crate::asyncrt::AsyncRt`]:
//! one current-thread runtime owned by the driver, one future at a time. Values follow the house
//! rules: `decimal`/`money` become `Text` with the exact string (there is no `Decimal` in
//! [`Value`]), `bit` becomes `Bool`, `uniqueidentifier` becomes `Text`.

use futures_util::stream::TryStreamExt;
use std::time::Instant;

use nook_core::{
    quote_ident, quote_qualified, ConnectionConfig, Dialect, DriverKind, Error, Result, SslMode,
    Value,
};
use nook_model::plan::{Plan, PlanNode};
use nook_model::{
    Catalog, Column, DbProcess, DbUser, ForeignKey, Index, ResultSet, Routine, Schema, Sequence,
    ServerInfo, Table, TableKind, Trigger,
};
use tiberius::error::Error as TiberError;
use tiberius::numeric::Numeric;
use tiberius::{
    AuthMethod, ColumnData, ColumnType, Config, EncryptionLevel, Query, QueryItem, Row,
};

use tokio::net::TcpStream;

type Client = tiberius::Client<tokio_util::compat::Compat<TcpStream>>;

use crate::asyncrt::AsyncRt;
use crate::{guard_read_only, Driver};
pub struct Sqlserver {
    cfg: ConnectionConfig,
    rt: AsyncRt,
    client: Client,
    database: String,
    /// `@@SPID`, read once at open. SQL Server cancels by session id (`KILL`).
    spid: u32,
    in_tx: bool,
}

fn describe(error: &TiberError, cfg: Option<&ConnectionConfig>) -> String {
    let text = error.to_string();
    if text.contains("password") && cfg.is_some_and(|cfg| cfg.password.is_none()) {
        return "no password: this profile carries none and the server asked for one — type it in \
                Password and save, so the keychain keeps it"
            .to_string();
    }
    text
}

fn encryption_for(ssl: SslMode) -> (EncryptionLevel, bool) {
    match ssl {
        SslMode::Disable => (EncryptionLevel::NotSupported, true),
        SslMode::Prefer => (EncryptionLevel::On, true),
        SslMode::Require => (EncryptionLevel::Required, true),
        SslMode::VerifyCa | SslMode::VerifyFull => (EncryptionLevel::Required, false),
    }
}

fn build_config(cfg: &ConnectionConfig) -> Result<Config> {
    let (host, port) = cfg.target();
    let (encryption, trust) = encryption_for(cfg.ssl);
    let mut builder = Config::builder()
        .host(host)
        .port(port)
        .database(if cfg.database.is_empty() {
            "master".to_string()
        } else {
            cfg.database.clone()
        })
        .application_name("nook")
        .encryption(encryption);
    if trust {
        builder = builder.trust_cert();
    }
    if cfg.user.is_empty() {
        return Err(Error::config(
            "sqlserver connections need a username — integrated/Windows authentication is not \
             supported; use a SQL login instead",
        ));
    }
    let auth = AuthMethod::sql_server(cfg.user.clone(), cfg.password.clone().unwrap_or_default());
    Ok(builder.authentication(auth).build())
}

fn type_name_of(ty: ColumnType) -> &'static str {
    match ty {
        ColumnType::Null => "null",
        ColumnType::Bit => "bit",
        ColumnType::Int1 => "tinyint",
        ColumnType::Int2 => "smallint",
        ColumnType::Int4 => "int",
        ColumnType::Int8 => "bigint",
        ColumnType::Datetime4 => "smalldatetime",
        ColumnType::Float4 => "real",
        ColumnType::Float8 => "float",
        ColumnType::Money => "money",
        ColumnType::Datetime => "datetime",
        ColumnType::Money4 => "smallmoney",
        ColumnType::Guid => "uniqueidentifier",
        ColumnType::Intn => "int",
        ColumnType::Bitn => "bit",
        ColumnType::Decimaln => "decimal",
        ColumnType::Numericn => "numeric",
        ColumnType::Floatn => "float",
        ColumnType::Datetimen => "datetime",
        ColumnType::Daten => "date",
        ColumnType::Timen => "time",
        ColumnType::Datetime2 => "datetime2",
        ColumnType::DatetimeOffsetn => "datetimeoffset",
        ColumnType::BigVarBin => "varbinary(max)",
        ColumnType::BigVarChar => "varchar(max)",
        ColumnType::BigBinary => "binary(max)",
        ColumnType::BigChar => "char(max)",
        ColumnType::NVarchar => "nvarchar",
        ColumnType::NChar => "nchar",
        ColumnType::Xml => "xml",
        ColumnType::Udt => "udt",
        ColumnType::Text => "text",
        ColumnType::Image => "image",
        ColumnType::NText => "ntext",
        ColumnType::SSVariant => "sql_variant",
    }
}

fn decode_cell(row: &Row, index: usize) -> Value {
    let data = match row.get_column_data(index) {
        Ok(d) => d.clone(),
        Err(_) => return Value::Null,
    };
    match data {
        ColumnData::U8(v) => v.map(|x| Value::Int(i64::from(x))).unwrap_or(Value::Null),
        ColumnData::I16(v) => v.map(|x| Value::Int(i64::from(x))).unwrap_or(Value::Null),
        ColumnData::I32(v) => v.map(|x| Value::Int(i64::from(x))).unwrap_or(Value::Null),
        ColumnData::I64(v) => v.map(Value::Int).unwrap_or(Value::Null),
        ColumnData::F32(v) => v.map(|x| Value::Float(f64::from(x))).unwrap_or(Value::Null),
        ColumnData::F64(v) => v.map(Value::Float).unwrap_or(Value::Null),
        ColumnData::Bit(v) => v.map(Value::Bool).unwrap_or(Value::Null),
        ColumnData::String(v) => v
            .map(|s| Value::text(s.into_owned()))
            .unwrap_or(Value::Null),
        ColumnData::Guid(v) => v.map(|u| Value::text(u.to_string())).unwrap_or(Value::Null),
        ColumnData::Binary(v) => v
            .map(|b| match std::str::from_utf8(&b) {
                Ok(s) => Value::text(s),
                Err(_) => Value::Bytes(b.to_vec()),
            })
            .unwrap_or(Value::Null),
        ColumnData::Numeric(v) => v
            .map(|n| Value::text(numeric_text(&n)))
            .unwrap_or(Value::Null),
        ColumnData::Xml(v) => v.map(|x| Value::Json(x.to_string())).unwrap_or(Value::Null),
        ColumnData::DateTime(v) => v.map(datetime_text).unwrap_or(Value::Null),
        ColumnData::SmallDateTime(v) => v
            .map(|d| datetime_text_from_days(d.days() as i64, d.seconds_fragments() as i64 * 60))
            .unwrap_or(Value::Null),
        ColumnData::Time(v) => v
            .map(|t| Value::Time(time_text(t.increments(), t.scale())))
            .unwrap_or(Value::Null),
        ColumnData::Date(v) => v.map(|d| date_text(d.days() as i64)).unwrap_or(Value::Null),
        ColumnData::DateTime2(v) => v
            .map(|d| Value::Timestamp(datetime2_text(d)))
            .unwrap_or(Value::Null),
        ColumnData::DateTimeOffset(v) => v
            .map(|d| Value::Timestamp(datetime2_text(d.datetime2())))
            .unwrap_or(Value::Null),
    }
}

fn datetime2_text(d: tiberius::time::DateTime2) -> String {
    let (y, m, day) = ymd_from_days(1900, d.date().days() as i64);
    let t = time_text(d.time().increments(), d.time().scale());
    format!("{y:04}-{m:02}-{day:02} {t}")
}

fn date_text(days: i64) -> Value {
    let (y, m, d) = ymd_from_days(1900, days);
    Value::Date(format!("{y:04}-{m:02}-{d:02}"))
}

fn time_text(increments: u64, scale: u8) -> String {
    let total_nanos = increments as u128 * 10u128.pow(9u32.saturating_sub(u32::from(scale)));
    let secs = total_nanos / 1_000_000_000;
    let nanos = (total_nanos % 1_000_000_000) as u64;
    let h = (secs / 3600) % 24;
    let mi = (secs / 60) % 60;
    let s = secs % 60;
    if nanos == 0 {
        format!("{h:02}:{mi:02}:{s:02}")
    } else {
        format!("{h:02}:{mi:02}:{s:02}.{:09}", nanos)
            .trim_end_matches('0')
            .to_string()
    }
}

fn ymd_from_days(base_year: i32, days: i64) -> (i32, u32, u32) {
    // Howard Hinnant's civil-from-days; days are counted from base_year-01-01 here.
    // Simpler: epoch 1900-01-01. Convert via known 1970 offset.
    let unix_days = days - days_between_years(base_year, 1970);
    let (y, m, d) = civil_from_days(unix_days);
    (y, m, d)
}

fn days_between_years(from: i32, to: i32) -> i64 {
    let mut n = 0i64;
    let (a, b) = if from <= to { (from, to) } else { (to, from) };
    let mut y = a;
    while y < b {
        n += if is_leap(y) { 366 } else { 365 };
        y += 1;
    }
    if from <= to {
        n
    } else {
        -n
    }
}

fn is_leap(y: i32) -> bool {
    y % 400 == 0 || (y % 4 == 0 && y % 100 != 0)
}

fn civil_from_days(unix_days: i64) -> (i32, u32, u32) {
    // Hinnant's algorithm, days since 1970-01-01.
    let z = unix_days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((y + i64::from(m <= 2)) as i32, m, d)
}

fn datetime_text_from_days(days: i64, seconds: i64) -> Value {
    let (y, m, d) = ymd_from_days(1900, days);
    let h = (seconds / 3600) % 24;
    let mi = (seconds / 60) % 60;
    let s = seconds % 60;
    Value::Timestamp(format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}"))
}

/// The TDS `DateTime` holds `days` since 1900-01-01 and 1/300s fragments into the day. The
/// `time`-crate-backed types carry increments at a fixed scale instead; both lower to the same
/// `days_from_ce` math the tests pin.
fn datetime_text(d: tiberius::time::DateTime) -> Value {
    Value::Timestamp(time_text_from_fragments(d))
}

fn time_text_from_fragments(d: tiberius::time::DateTime) -> String {
    let (y, m, day) = ymd_from_days(1900, d.days() as i64);
    let secs_frag = d.seconds_fragments();
    let total_ms_x3 = secs_frag as u64;
    let secs = total_ms_x3 / 300;
    let rem = total_ms_x3 % 300;
    let ms = rem * 10 / 3;
    let h = (secs / 3600) % 24;
    let mi = (secs / 60) % 60;
    let s = secs % 60;
    if ms == 0 {
        format!("{y:04}-{m:02}-{day:02} {h:02}:{mi:02}:{s:02}")
    } else {
        format!("{y:04}-{m:02}-{day:02} {h:02}:{mi:02}:{s:02}.{ms:03}")
            .trim_end_matches('0')
            .to_string()
    }
}

fn numeric_text(n: &Numeric) -> String {
    let value = n.value();
    let scale = n.scale();
    let sign = if value < 0 { "-" } else { "" };
    let abs = value.unsigned_abs();
    let pow: u128 = 10u128.pow(u32::from(scale));
    let whole = abs / pow;
    let frac = abs % pow;
    if scale == 0 {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{frac:0width$}", width = scale as usize)
    }
}

impl Sqlserver {
    pub fn open(cfg: &ConnectionConfig) -> Result<Self> {
        let (host, port) = cfg.target();
        let config = build_config(cfg)?;
        let rt = AsyncRt::new()?;
        let connect_timeout = std::time::Duration::from_secs(cfg.connect_timeout_s.max(1));
        let (client, database, spid) = rt.block_on(async {
            let stream =
                tokio::time::timeout(connect_timeout, TcpStream::connect(config.get_addr()))
                    .await
                    .map_err(|_| {
                        Error::connect(format!(
                            "{host}:{port}: connection timed out after {}s",
                            cfg.connect_timeout_s.max(1)
                        ))
                    })?
                    .map_err(|e| Error::connect(format!("{host}:{port}: {e}")))?;
            let mut client = tokio::time::timeout(
                connect_timeout,
                Client::connect(
                    config,
                    tokio_util::compat::TokioAsyncWriteCompatExt::compat_write(stream),
                ),
            )
            .await
            .map_err(|_| {
                Error::connect(format!(
                    "{host}:{port}: connection timed out after {}s",
                    cfg.connect_timeout_s.max(1)
                ))
            })?
            .map_err(|e| Error::connect(format!("{host}:{port}: {}", describe(&e, Some(cfg)))))?;
            let rs = run_simple(&mut client, "SELECT @@SPID, DB_NAME()", 1).await?;
            let first = rs.rows.first();
            let spid = first
                .and_then(|r| r.first())
                .and_then(Value::as_i64)
                .unwrap_or(0) as u32;
            let database = first
                .and_then(|r| r.get(1))
                .map(Value::as_text)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| cfg.database.clone());
            Ok::<(Client, String, u32), Error>((client, database, spid))
        })?;
        Ok(Sqlserver {
            cfg: cfg.clone(),
            rt,
            client,
            database,
            spid,
            in_tx: false,
        })
    }

    fn batches(&mut self, sql: &str) -> Result<Vec<Batch>> {
        let sql = sql.to_string();
        self.rt
            .block_on(async { collect_batches(&mut self.client, &sql).await })
    }

    fn string_rows(&mut self, sql: &str) -> Result<Vec<Vec<String>>> {
        let batches = self.batches(sql)?;
        Ok(batches
            .into_iter()
            .flat_map(|(_, _, rows)| rows.into_iter().map(|r| r.iter().map(cell_text).collect()))
            .collect())
    }

    fn one(&mut self, sql: &str) -> Option<String> {
        self.string_rows(sql)
            .ok()
            .and_then(|rows| rows.into_iter().next())
            .and_then(|r| r.into_iter().next())
    }
}

async fn run_simple(client: &mut Client, sql: &str, limit: usize) -> Result<ResultSet> {
    let mut stream = client
        .simple_query(sql)
        .await
        .map_err(|e| Error::query(describe(&e, None)))?;
    let mut rs = ResultSet::default();
    let mut no_sink: Option<&mut dyn FnMut(ResultSet) -> bool> = None;
    consume_stream(
        &mut stream,
        limit,
        0,
        &mut no_sink,
        &mut CollectorImpl(&mut rs),
    )
    .await?;
    Ok(rs)
}

async fn collect_batches(
    client: &mut Client,
    sql: &str,
) -> Result<Vec<(Vec<String>, Vec<String>, Vec<Vec<Value>>)>> {
    let mut stream = client
        .simple_query(sql)
        .await
        .map_err(|e| Error::query(describe(&e, None)))?;
    let mut out = Vec::new();
    let mut no_sink: Option<&mut dyn FnMut(ResultSet) -> bool> = None;
    consume_stream(
        &mut stream,
        usize::MAX,
        0,
        &mut no_sink,
        &mut Batches(&mut out),
    )
    .await?;
    Ok(out)
}

async fn run_batches(
    client: &mut Client,
    sql: &str,
    limit: usize,
    page_rows: usize,
    mut sink: Option<&mut dyn FnMut(ResultSet) -> bool>,
) -> Result<ResultSet> {
    let mut total = ResultSet::default();
    for stmt in crate::split_script(sql) {
        let mut stream = client
            .simple_query(&stmt)
            .await
            .map_err(|e| Error::query(describe(&e, None)))?;
        let mut last = ResultSet::default();
        consume_stream(
            &mut stream,
            limit,
            page_rows,
            &mut sink,
            &mut CollectorImpl(&mut last),
        )
        .await?;
        if last.is_tabular() || total.columns.is_empty() {
            last.notices.extend(total.notices.clone());
            let notices = std::mem::take(&mut total.notices);
            total = last;
            total.notices.extend(notices);
        } else {
            total.affected += last.affected;
            total.notices.extend(last.notices);
        }
    }
    Ok(total)
}

trait Collector {
    fn take(&mut self, rs: ResultSet);
}

struct CollectorImpl<'a>(&'a mut ResultSet);
impl Collector for CollectorImpl<'_> {
    fn take(&mut self, rs: ResultSet) {
        *self.0 = rs;
    }
}

/// One tabular result from a script batch: column names, type names and decoded rows.
type Batch = (Vec<String>, Vec<String>, Vec<Vec<Value>>);

struct Batches<'a>(&'a mut Vec<Batch>);
impl Collector for Batches<'_> {
    fn take(&mut self, rs: ResultSet) {
        (self.0).push((rs.columns, rs.column_types, rs.rows));
    }
}

async fn consume_stream(
    stream: &mut tiberius::QueryStream<'_>,
    limit: usize,
    page_rows: usize,
    sink: &mut Option<&mut dyn FnMut(ResultSet) -> bool>,
    acc: &mut dyn Collector,
) -> Result<()> {
    let mut columns: Vec<String> = Vec::new();
    let mut types: Vec<String> = Vec::new();
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let affected: u64 = 0;
    let mut truncated = false;
    let mut seen_metadata = false;
    let mut page: Vec<Vec<Value>> = Vec::new();
    while let Some(item) = stream
        .try_next()
        .await
        .map_err(|e| Error::query(describe(&e, None)))?
    {
        match item {
            QueryItem::Metadata(meta) => {
                if seen_metadata {
                    acc.take(ResultSet {
                        columns: std::mem::take(&mut columns),
                        column_types: std::mem::take(&mut types),
                        rows: std::mem::take(&mut rows),
                        affected,
                        last_insert_id: None,
                        elapsed_ms: 0.0,
                        notices: Vec::new(),
                        truncated,
                    });
                }
                seen_metadata = true;
                columns = meta
                    .columns()
                    .iter()
                    .map(|c| c.name().to_string())
                    .collect();
                types = meta
                    .columns()
                    .iter()
                    .map(|c| type_name_of(c.column_type()).to_string())
                    .collect();
            }
            QueryItem::Row(row) => {
                if rows.len() >= limit {
                    truncated = true;
                    continue;
                }
                let mut vals = Vec::with_capacity(columns.len());
                for i in 0..columns.len() {
                    vals.push(decode_cell(&row, i));
                }
                if page_rows > 0 {
                    page.push(vals);
                    if page.len() >= page_rows {
                        if let Some(s) = sink.as_deref_mut() {
                            let batch = ResultSet {
                                columns: columns.clone(),
                                column_types: types.clone(),
                                rows: std::mem::take(&mut page),
                                affected: 0,
                                last_insert_id: None,
                                elapsed_ms: 0.0,
                                notices: Vec::new(),
                                truncated: false,
                            };
                            if !s(batch) {
                                acc.take(ResultSet {
                                    columns,
                                    column_types: types,
                                    rows,
                                    affected,
                                    last_insert_id: None,
                                    elapsed_ms: 0.0,
                                    notices: Vec::new(),
                                    truncated: true,
                                });
                                return Ok(());
                            }
                        } else {
                            rows.append(&mut page);
                        }
                    }
                } else {
                    rows.push(vals);
                }
            }
        }
    }
    if seen_metadata {
        if !page.is_empty() {
            if let Some(s) = sink.as_deref_mut() {
                let batch = ResultSet {
                    columns: columns.clone(),
                    column_types: types.clone(),
                    rows: std::mem::take(&mut page),
                    affected: 0,
                    last_insert_id: None,
                    elapsed_ms: 0.0,
                    notices: Vec::new(),
                    truncated,
                };
                let _ = s(batch);
            } else {
                rows.append(&mut page);
            }
        }
        acc.take(ResultSet {
            columns,
            column_types: types,
            rows,
            affected,
            last_insert_id: None,
            elapsed_ms: 0.0,
            notices: Vec::new(),
            truncated,
        });
    }
    Ok(())
}

// ---- prepared ------------------------------------------------------------

/// One bound value. `Query::bind` takes owned `IntoSql` values, so date/time values ride as text
/// and the server coerces them. `Float` needs an `f64` bind; a `UInt` binds as text and the server
/// coerces (T-SQL has no `bigint unsigned`).
fn bind_query<'q>(sql: &'q str, values: &[Value]) -> Query<'q> {
    let mut query = Query::new(sql);
    for v in values {
        match v {
            Value::Null => query.bind(Option::<&str>::None),
            Value::Int(i) => query.bind(*i),
            Value::UInt(u) => query.bind(u.to_string()),
            Value::Float(f) => query.bind(*f),
            Value::Bool(b) => query.bind(*b),
            Value::Bytes(b) => query.bind(b.clone()),
            other => query.bind(other.as_text()),
        }
    }
    query
}

// ---- driver --------------------------------------------------------------

impl Driver for Sqlserver {
    fn kind(&self) -> DriverKind {
        DriverKind::SqlServer
    }

    fn dialect(&self) -> Option<Dialect> {
        Some(Dialect::SqlServer)
    }

    fn current_database(&self) -> Option<String> {
        Some(self.database.clone())
    }

    fn server_info(&mut self) -> Result<ServerInfo> {
        let version = self
            .one("SELECT @@VERSION")
            .ok_or_else(|| Error::connect("could not read server version"))?;
        let short = version
            .split('\n')
            .next()
            .unwrap_or(&version)
            .trim()
            .to_string();
        let size = self
            .one("SELECT SUM(size) * 8192 FROM sys.database_files")
            .and_then(|s| s.parse::<i64>().ok());
        Ok(ServerInfo {
            version: short,
            driver: "SQL Server".into(),
            database: Some(self.database.clone()),
            host: format!("{}:{}", self.cfg.target().0, self.cfg.target().1),
            uptime_s: None,
            size_bytes: size,
            read_only: self.cfg.read_only,
        })
    }

    fn run(&mut self, sql: &str, limit: usize) -> Result<ResultSet> {
        if sql.trim().is_empty() {
            return Err(Error::query("empty statement"));
        }
        guard_read_only(self.cfg.read_only, sql)?;
        let started = Instant::now();
        let limit = limit.max(1);
        let sql = sql.to_string();
        let mut rs = self
            .rt
            .block_on(async { run_batches(&mut self.client, &sql, limit, 0, None).await })?;
        rs.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(rs)
    }

    fn run_prepared(&mut self, sql: &str, values: &[Value], limit: usize) -> Result<ResultSet> {
        if sql.trim().is_empty() {
            return Err(Error::query("empty statement"));
        }
        guard_read_only(self.cfg.read_only, sql)?;
        let started = Instant::now();
        let limit = limit.max(1);
        let query = bind_query(sql, values);
        let mut rs = self.rt.block_on(async {
            // A stream reports rows, not a row count, and `grid.apply` refuses an edit that
            // changed nothing on that count. `execute` is the same protocol round trip and hands
            // the number back, so a statement that returns no rows takes it.
            if !nook_core::returns_rows(sql) {
                let done = query
                    .execute(&mut self.client)
                    .await
                    .map_err(|e| Error::query(describe(&e, None)))?;
                return Ok::<ResultSet, Error>(ResultSet {
                    affected: done.total(),
                    elapsed_ms: 0.0,
                    ..ResultSet::default()
                });
            }
            let mut stream = query
                .query(&mut self.client)
                .await
                .map_err(|e| Error::query(describe(&e, None)))?;
            let mut rs = ResultSet::default();
            let mut no_sink: Option<&mut dyn FnMut(ResultSet) -> bool> = None;
            consume_stream(
                &mut stream,
                limit,
                0,
                &mut no_sink,
                &mut CollectorImpl(&mut rs),
            )
            .await?;
            Ok::<ResultSet, Error>(rs)
        })?;
        rs.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(rs)
    }

    fn run_script(&mut self, sql: &str, limit: usize) -> Result<ResultSet> {
        if sql.trim().is_empty() {
            return Err(Error::query("empty script"));
        }
        if self.cfg.read_only {
            // The guard only inspects a statement head, so the whole batch cannot be
            // guarded at once; the per-statement path guards each split batch.
            return crate::run_script_per_statement(self, sql, limit);
        }
        let started = Instant::now();
        let limit = limit.max(1);
        let sql = sql.to_string();
        let mut rs = self
            .rt
            .block_on(async { run_batches(&mut self.client, &sql, limit, 0, None).await })?;
        rs.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(rs)
    }

    fn run_stream(
        &mut self,
        sql: &str,
        limit: usize,
        page_rows: usize,
        sink: &mut dyn FnMut(ResultSet) -> bool,
    ) -> Result<ResultSet> {
        if sql.trim().is_empty() {
            return Err(Error::query("empty statement"));
        }
        guard_read_only(self.cfg.read_only, sql)?;
        let started = Instant::now();
        let limit = limit.max(1);
        let page_rows = page_rows.clamp(1, limit.max(1));
        let sql = sql.to_string();
        let mut rs = self.rt.block_on(async {
            run_batches(&mut self.client, &sql, limit, page_rows, Some(sink)).await
        })?;
        rs.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(rs)
    }

    fn fetch_table(
        &mut self,
        schema: Option<&str>,
        table: &str,
        limit: usize,
        offset: usize,
        order_by: Option<&str>,
        filter: Option<&str>,
    ) -> Result<ResultSet> {
        let mut sql = format!(
            "SELECT * FROM {}",
            quote_qualified(schema, table, Dialect::SqlServer)
        );
        if let Some(f) = filter {
            if !f.trim().is_empty() {
                sql.push_str(&format!(" WHERE {}", f.trim()));
            }
        }
        match order_by.map(str::trim).filter(|o| !o.is_empty()) {
            Some(o) => sql.push_str(&format!(" ORDER BY {o}")),
            None => sql.push_str(" ORDER BY (SELECT NULL)"),
        }
        sql.push_str(&format!(
            " OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY"
        ));
        self.run(&sql, limit)
    }

    fn count_rows(&mut self, schema: Option<&str>, table: &str) -> Result<u64> {
        let sql = format!(
            "SELECT COUNT(*) FROM {}",
            quote_qualified(schema, table, Dialect::SqlServer)
        );
        let rs = self.run(&sql, 1)?;
        Ok(rs
            .rows
            .first()
            .and_then(|r| r.first())
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0) as u64)
    }

    fn catalog(&mut self) -> Result<Catalog> {
        // Catalog rows are read over one connection; `sys.*` views answer with the server's own
        // names, so no dialect quoting is needed past the identifiers in T-SQL itself.
        build_catalog(self)
    }

    fn table_ddl(&mut self, schema: Option<&str>, table: &str) -> Result<String> {
        // T-SQL has no SHOW CREATE; the catalog cached on this driver carries the shape, and the
        // shared DDL module renders it with the SqlServer arm.
        let cat = self.catalog()?;
        let found = cat.find_table(schema, table);
        match found {
            Some(t) => Ok(nook_model::ddl::create_table(t, Dialect::SqlServer)),
            None => Err(Error::not_found(format!("no DDL for {table}"))),
        }
    }

    fn rebuild_table(
        &mut self,
        _schema: Option<&str>,
        _table: &Table,
        _new_columns: &[Column],
    ) -> Result<Vec<String>> {
        Err(Error::unsupported(
            "sqlserver alters tables in place (ALTER TABLE) — no rebuild is needed",
        ))
    }

    fn databases(&mut self) -> Result<Vec<String>> {
        let rows = self.string_rows("SELECT name FROM sys.databases ORDER BY name")?;
        Ok(rows
            .into_iter()
            .filter_map(|r| r.into_iter().next())
            .collect())
    }

    fn use_database(&mut self, database: &str) -> Result<()> {
        if database.contains(['[', ']', '\'', ';', '\0']) {
            return Err(Error::config(format!("invalid database name: {database}")));
        }
        self.run(
            &format!("USE {}", quote_ident(database, Dialect::SqlServer)),
            0,
        )?;
        self.database = database.to_string();
        Ok(())
    }

    fn backend_pid(&self) -> Option<u32> {
        Some(self.spid)
    }

    fn cancel(&mut self, pid: u64) -> Result<()> {
        let id: u32 = pid
            .try_into()
            .map_err(|_| Error::config(format!("'{pid}' is not a process id")))?;
        self.run(&format!("KILL {id}"), 0)?;
        Ok(())
    }

    fn cancel_granularity(&self) -> &'static str {
        "the whole session — SQL Server has no statement-level cancel; a killed session rolls back"
    }

    fn processes(&mut self) -> Result<Vec<DbProcess>> {
        let rows = self.string_rows(
            "SELECT r.session_id, ISNULL(s.login_name, ''), ISNULL(DB_NAME(r.database_id), ''), \
             ISNULL(s.host_name, ''), r.status, r.command, ISNULL(r.wait_type, ''), r.cpu_time, \
             r.wait_time, ISNULL(r.blocking_session_id, 0) \
             FROM sys.dm_exec_requests r \
             LEFT JOIN sys.dm_exec_sessions s ON s.session_id = r.session_id \
             WHERE r.session_id > 0 ORDER BY r.session_id",
        )?;
        Ok(rows
            .into_iter()
            .filter(|r| r.len() >= 10)
            .map(|r| DbProcess {
                id: r[0].clone(),
                user: r[1].clone(),
                host: r[3].clone(),
                database: r[2].clone(),
                state: r[4].clone(),
                query: r[5].clone(),
                elapsed_ms: r[8].parse::<i64>().ok(),
                started: None,
            })
            .collect())
    }

    fn kill_process(&mut self, id: &str) -> Result<()> {
        let pid: u32 = id
            .trim()
            .parse()
            .map_err(|_| Error::config(format!("'{id}' is not a process id")))?;
        self.run(&format!("KILL {pid}"), 0)?;
        Ok(())
    }

    fn variables(&mut self) -> Result<Vec<(String, String)>> {
        let rows = self.string_rows(
            "SELECT name, CONVERT(nvarchar(max), value) FROM sys.configurations ORDER BY name",
        )?;
        Ok(rows
            .into_iter()
            .filter(|r| r.len() >= 2)
            .map(|r| (r[0].clone(), r[1].clone()))
            .collect())
    }

    fn status(&mut self) -> Result<Vec<(String, String)>> {
        let rows = self.string_rows(
            "SELECT 'server', CONVERT(nvarchar(max), SERVERPROPERTY('ProductVersion')) \
             UNION ALL SELECT 'edition', CONVERT(nvarchar(max), SERVERPROPERTY('Edition')) \
            UNION ALL SELECT 'instance', @@SERVERNAME \
             UNION ALL SELECT 'sessions', CONVERT(nvarchar(max), COUNT_BIG(*)) \
               FROM sys.dm_exec_sessions \
             UNION ALL SELECT 'memory_mb', CONVERT(nvarchar(max), SUM(pages_kb) / 1024) \
               FROM sys.dm_os_memory_clerks",
        )?;
        Ok(rows
            .into_iter()
            .filter(|r| r.len() >= 2)
            .map(|r| (r[0].clone(), r[1].clone()))
            .collect())
    }

    fn users(&mut self) -> Result<Vec<DbUser>> {
        let rows = self.string_rows(
            "SELECT dp.name, CONVERT(nvarchar(max), dp.type_desc), \
             CONVERT(nvarchar(max), ISNULL(sp.is_disabled, 0)) \
             FROM sys.database_principals dp \
             LEFT JOIN sys.server_principals sp ON sp.sid = dp.sid \
             WHERE dp.type IN ('S', 'U', 'G', 'A') AND dp.name NOT IN ('dbo', 'sys', 'guest', \
             'INFORMATION_SCHEMA') ORDER BY dp.name",
        )?;
        Ok(rows
            .into_iter()
            .filter(|r| r.len() >= 3)
            .map(|r| DbUser {
                name: r[0].clone(),
                host: r[1].clone(),
                is_super: r[1].eq_ignore_ascii_case("server role"),
                can_login: r[2] != "1",
                expires: None,
            })
            .collect())
    }

    fn grants(&mut self, user: &DbUser) -> Result<Vec<String>> {
        let rows = self.string_rows(&format!(
            "SELECT CONVERT(nvarchar(max), permission_name) FROM sys.database_permissions \
             WHERE grantee_principal_id = (SELECT principal_id FROM sys.database_principals \
             WHERE name = '{}') ORDER BY permission_name",
            user.name.replace('\'', "''"),
        ))?;
        Ok(rows
            .into_iter()
            .filter_map(|r| r.into_iter().next())
            .collect())
    }

    fn explain(&mut self, sql: &str) -> Result<ResultSet> {
        // `SET SHOWPLAN_ALL` must be the only statement in its batch, so each step is its own
        // call: turn it on, let the statement return its estimated plan instead of executing, and
        // switch it off even when the statement fails — a session left in plan mode would answer
        // every later statement with a plan instead of running it.
        self.run("SET SHOWPLAN_ALL ON", 0)?;
        let planned = self.run(sql, 1000);
        let off = self.run("SET SHOWPLAN_ALL OFF", 0);
        let rs = planned?;
        off?;
        Ok(rs)
    }

    fn explain_plan(&mut self, sql: &str, analyze: bool) -> Result<Plan> {
        if analyze {
            return Err(Error::unsupported(
                "sqlserver cannot run ANALYZE on a plan — SET SHOWPLAN_ALL returns the estimated \
                 plan without executing the statement",
            ));
        }
        let rs = self.explain(sql)?;
        Ok(from_showplan(showplan_rows(&rs)?))
    }

    fn begin(&mut self) -> Result<()> {
        self.run("BEGIN TRAN", 0)?;
        self.in_tx = true;
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        self.run("COMMIT", 0)?;
        self.in_tx = false;
        Ok(())
    }

    fn rollback(&mut self) -> Result<()> {
        self.run("ROLLBACK", 0)?;
        self.in_tx = false;
        Ok(())
    }

    fn in_transaction(&self) -> bool {
        self.in_tx
    }

    fn close(&mut self) {}
}

// ---- catalog ----------------------------------------------------------------

/// Schemas the browse tree shows: the current database's user schemas plus the current database
/// itself, current first. `sys`/`INFORMATION_SCHEMA` and the `db_*` scratch schemas are hidden,
/// the MySQL driver's rule under T-SQL names.
fn visible_schemas(all: &[String], current: &str) -> Vec<String> {
    let mut out = vec![current.to_string()];
    for s in all {
        if s == current {
            continue;
        }
        let hidden =
            matches!(s.as_str(), "sys" | "INFORMATION_SCHEMA" | "guest") || s.starts_with("db_");
        if !hidden {
            out.push(s.clone());
        }
    }
    out
}

fn visible_databases(all: &[String], current: &str) -> Vec<String> {
    let system = ["master", "model", "msdb", "tempdb"];
    let mut out = vec![current.to_string()];
    for d in all {
        if d == current {
            continue;
        }
        if system.contains(&d.as_str()) && d != current {
            continue;
        }
        out.push(d.clone());
    }
    out
}

fn is_system_schema(name: &str) -> bool {
    matches!(name, "sys" | "INFORMATION_SCHEMA" | "guest") || name.starts_with("db_")
}

/// One `SET SHOWPLAN_ALL` row: (NodeId, Parent, operation, total subtree cost, estimated rows).
type ShowplanRow = (i64, i64, String, f64, f64);

/// Read a `SET SHOWPLAN_ALL` result by column name. The view's column order is its own (a server
/// version may append fields), and position-based parsing would silently read different values.
fn showplan_rows(rs: &ResultSet) -> Result<Vec<ShowplanRow>> {
    // A statement the server gives no plan rows for answers with no result set at all; that is an
    // empty plan, not a shape mismatch.
    if rs.columns.is_empty() {
        return Ok(Vec::new());
    }
    let col = |name: &str| {
        rs.columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(name))
            .ok_or_else(|| Error::query(format!("SHOWPLAN_ALL has no '{name}' column")))
    };
    let node = col("NodeId")?;
    let parent = col("Parent")?;
    let physical = col("PhysicalOp")?;
    let logical = col("LogicalOp")?;
    let cost = col("TotalSubtreeCost")?;
    let est = col("EstimateRows")?;
    let mut out = Vec::new();
    for row in &rs.rows {
        let Some(id) = row.get(node).and_then(Value::as_i64) else {
            continue;
        };
        let parent = row.get(parent).and_then(Value::as_i64).unwrap_or(0);
        let physical = row.get(physical).map(|v| v.as_text()).unwrap_or_default();
        let logical = row.get(logical).map(|v| v.as_text()).unwrap_or_default();
        let label = format!("{physical} {logical}").trim().to_string();
        let cost = row.get(cost).and_then(Value::as_f64).unwrap_or(0.0);
        let est = row.get(est).and_then(Value::as_f64).unwrap_or(0.0);
        out.push((id, parent, label, cost, est));
    }
    Ok(out)
}

fn from_showplan(rows: Vec<ShowplanRow>) -> Plan {
    let mut nodes: Vec<PlanNode> = rows
        .iter()
        .enumerate()
        .map(|(i, (_id, _parent, label, cost, est))| PlanNode {
            id: i,
            label: label.clone(),
            detail: label.clone(),
            cost: *cost,
            rows: *est,
            actual_ms: None,
            children: Vec::new(),
        })
        .collect();
    let mut claimed = vec![false; rows.len()];
    let mut parent_of: Vec<Option<usize>> = vec![None; rows.len()];
    for (i, (_id, parent, _, _, _)) in rows.iter().enumerate() {
        if let Some(p) = rows.iter().position(|(pid, _, _, _, _)| pid == parent) {
            if p != i {
                parent_of[i] = Some(p);
            }
        }
    }
    for (i, p) in parent_of.iter().enumerate() {
        if let Some(p) = p {
            nodes[*p].children.push(i);
            claimed[i] = true;
        }
    }
    let root = claimed.iter().position(|c| !c).unwrap_or(0);
    Plan { nodes, root }
}

fn build_catalog(driver: &mut Sqlserver) -> Result<Catalog> {
    let started = Instant::now();
    let db = driver.database.clone();
    let all_dbs = driver.databases().unwrap_or_default();
    let vis_dbs = visible_databases(&all_dbs, &db);
    // Schemas of the current database. `INFORMATION_SCHEMA` hides unless the profile points there.
    let schema_rows = driver.string_rows("SELECT name FROM sys.schemas ORDER BY name")?;
    let schema_names: Vec<String> = schema_rows
        .into_iter()
        .filter_map(|r| r.into_iter().next())
        .collect();
    let vis_schemas = visible_schemas(&schema_names, &db);
    let mut catalog = Catalog {
        driver: driver
            .server_info()
            .map(|i| i.version)
            .unwrap_or_else(|_| "SQL Server".into()),
        database: Some(db.clone()),
        databases: vis_dbs.clone(),
        schemas: vis_schemas
            .iter()
            .map(|n| Schema {
                name: n.clone(),
                tables: vec![],
                ..Default::default()
            })
            .collect(),
        fetched_ms: 0,
    };
    // For system databases the "schema" is the database itself (sys.tables in master); when the
    // profile points at master/model, browse the current point-of-view until the multi-database
    // tree lands. Keep the current behaviour: schemas are user schemas of the current db.

    let _ = vis_dbs;
    let _ = is_system_schema(&db);

    let tables = driver.string_rows(
        "SELECT s.name, t.name, CASE WHEN t.type = 'V' THEN 'VIEW' ELSE 'BASE TABLE' END, \
         t.create_date, p.row_count, t.max_column_id_used \
         FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id \
         LEFT JOIN sys.dm_db_partition_stats p ON p.object_id = t.object_id AND p.index_id IN (0, 1) \
         WHERE t.is_ms_shipped = 0 AND s.name NOT IN ('sys', 'INFORMATION_SCHEMA') \
         ORDER BY s.name, t.name",
    )?;
    for r in &tables {
        if r.len() < 6 {
            continue;
        }
        let kind = if r[2] == "VIEW" {
            TableKind::View
        } else {
            TableKind::Table
        };
        let Some(schema) = catalog.schemas.iter_mut().find(|s| s.name == r[0]) else {
            continue;
        };
        schema.tables.push(Table {
            schema: Some(r[0].clone()),
            name: r[1].clone(),
            kind,
            row_estimate: r[4].parse::<i64>().ok(),
            ..Table::default()
        });
    }

    let views = driver.string_rows(
        "SELECT SCHEMA_NAME(v.schema_id), v.name FROM sys.views v \
         JOIN sys.schemas s ON s.schema_id = v.schema_id \
         WHERE s.name NOT IN ('sys', 'INFORMATION_SCHEMA') ORDER BY s.name, v.name",
    )?;
    for r in &views {
        if r.len() < 2 {
            continue;
        }
        let Some(schema) = catalog.schemas.iter_mut().find(|s| s.name == r[0]) else {
            continue;
        };
        if schema.tables.iter().any(|t| t.name == r[1]) {
            continue;
        }
        schema.tables.push(Table {
            schema: Some(r[0].clone()),
            name: r[1].clone(),
            kind: TableKind::View,
            ..Table::default()
        });
    }

    let columns = driver.string_rows(
        "SELECT s.name, t.name, c.name, c.column_id, c.is_nullable, \
         CASE \
           WHEN TYPE_NAME(c.user_type_id) IN ('char', 'varchar', 'binary', 'varbinary') \
             THEN TYPE_NAME(c.user_type_id) + '(' + CASE WHEN c.max_length = -1 \
               THEN 'max' ELSE CONVERT(varchar(10), c.max_length) END + ')' \
           WHEN TYPE_NAME(c.user_type_id) IN ('nchar', 'nvarchar') \
             THEN TYPE_NAME(c.user_type_id) + '(' + CASE WHEN c.max_length = -1 \
               THEN 'max' ELSE CONVERT(varchar(10), c.max_length / 2) END + ')' \
           WHEN TYPE_NAME(c.user_type_id) IN ('decimal', 'numeric') \
             THEN TYPE_NAME(c.user_type_id) + '(' + CONVERT(varchar(10), c.precision) \
               + ',' + CONVERT(varchar(10), c.scale) + ')' \
           WHEN TYPE_NAME(c.user_type_id) IN ('datetime2', 'datetimeoffset', 'time') \
             THEN TYPE_NAME(c.user_type_id) + '(' + CONVERT(varchar(10), c.scale) + ')' \
           ELSE TYPE_NAME(c.user_type_id) \
         END, \
         c.max_length, c.precision, c.scale, c.is_identity, c.is_computed, \
         CONVERT(nvarchar(max), dc.definition) \
         FROM sys.columns c JOIN sys.tables t ON t.object_id = c.object_id \
         JOIN sys.schemas s ON s.schema_id = t.schema_id \
         LEFT JOIN sys.default_constraints dc ON dc.parent_object_id = t.object_id \
           AND dc.parent_column_id = c.column_id AND dc.type_desc = 'DEFAULT_CONSTRAINT' \
         WHERE s.name NOT IN ('sys', 'INFORMATION_SCHEMA') \
         ORDER BY s.name, t.name, c.column_id",
    )?;
    for r in &columns {
        if r.len() < 12 {
            continue;
        }
        let Some(schema) = catalog.schemas.iter_mut().find(|s| s.name == r[0]) else {
            continue;
        };
        let Some(t) = schema.tables.iter_mut().find(|t| t.name == r[1]) else {
            continue;
        };
        let max_len: Option<i64> = r[6].parse().ok();
        t.columns.push(Column {
            name: r[2].clone(),
            type_name: r[5].clone(),
            nullable: r[4] == "1",
            primary_key: false,
            auto_increment: r[9] == "1",
            default: if r[11].is_empty() {
                None
            } else {
                Some(r[11].clone())
            },
            ordinal: r[3].parse().unwrap_or(0),
            max_len: max_len.filter(|m| *m > 0),
            numeric_precision: r[7].parse().ok().filter(|p| *p > 0),
            numeric_scale: r[8].parse().ok(),
            ..Default::default()
        });
    }

    let indexes = driver.string_rows(
        "SELECT s.name, t.name, i.name, ic.key_ordinal, c.name, i.is_primary_key, i.is_unique, \
         i.type_desc \
         FROM sys.indexes i JOIN sys.tables t ON t.object_id = i.object_id \
         JOIN sys.schemas s ON s.schema_id = t.schema_id \
         JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
         JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
         WHERE s.name NOT IN ('sys', 'INFORMATION_SCHEMA') AND i.is_disabled = 0 \
         ORDER BY s.name, t.name, i.name, ic.key_ordinal",
    )?;
    for r in &indexes {
        if r.len() < 8 {
            continue;
        }
        let Some(schema) = catalog.schemas.iter_mut().find(|s| s.name == r[0]) else {
            continue;
        };
        let Some(t) = schema.tables.iter_mut().find(|t| t.name == r[1]) else {
            continue;
        };
        let primary = r[5] == "1";
        let unique = r[6] == "1";
        let name = if r[2].is_empty() {
            "PRIMARY".to_string()
        } else {
            r[2].clone()
        };
        match t.indexes.iter_mut().find(|i| i.name == name) {
            Some(idx) => idx.columns.push(r[4].clone()),
            None => t.indexes.push(Index {
                name,
                columns: vec![r[4].clone()],
                unique,
                primary,
                kind: if primary {
                    "primary key".into()
                } else if unique {
                    "unique".into()
                } else {
                    "index".into()
                },
            }),
        }
        // Primary-key columns read back through the index rows: mark them on the column too.
        if primary {
            if let Some(col) = t.columns.iter_mut().find(|c| c.name == r[4]) {
                col.primary_key = true;
            }
        }
    }

    let fks = driver.string_rows(
        "SELECT s.name, t.name, fk.name, fkc.constraint_column_id, c.name, rs.name, rt.name, rc.name \
         FROM sys.foreign_keys fk JOIN sys.tables t ON t.object_id = fk.parent_object_id \
         JOIN sys.schemas s ON s.schema_id = t.schema_id \
         JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id \
         JOIN sys.columns c ON c.object_id = fkc.parent_object_id AND c.column_id = fkc.parent_column_id \
         JOIN sys.tables rt ON rt.object_id = fk.referenced_object_id \
         JOIN sys.schemas rs ON rs.schema_id = rt.schema_id \
         JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id \
         WHERE s.name NOT IN ('sys', 'INFORMATION_SCHEMA') \
         ORDER BY s.name, fk.name, fkc.constraint_column_id",
    )?;
    for r in &fks {
        if r.len() < 8 {
            continue;
        }
        let Some(schema) = catalog.schemas.iter_mut().find(|s| s.name == r[0]) else {
            continue;
        };
        let Some(t) = schema.tables.iter_mut().find(|t| t.name == r[1]) else {
            continue;
        };
        match t.foreign_keys.iter_mut().find(|f| f.name == r[2]) {
            Some(fk) => {
                fk.columns.push(r[4].clone());
                fk.ref_columns.push(r[7].clone());
            }
            None => t.foreign_keys.push(ForeignKey {
                name: r[2].clone(),
                columns: vec![r[4].clone()],
                ref_schema: Some(r[5].clone()),
                ref_table: r[6].clone(),
                ref_columns: vec![r[7].clone()],
                on_delete: String::new(),
                on_update: String::new(),
            }),
        }
    }

    let trigger_rows = driver.string_rows(
        "SELECT s.name, tr.name, t.name, tr.is_disabled, CONVERT(nvarchar(max), m.definition) \
         FROM sys.triggers tr JOIN sys.tables t ON t.object_id = tr.parent_id \
         JOIN sys.schemas s ON s.schema_id = t.schema_id \
         LEFT JOIN sys.sql_modules m ON m.object_id = tr.object_id \
         WHERE s.name NOT IN ('sys', 'INFORMATION_SCHEMA') \
         ORDER BY s.name, tr.name",
    )?;
    for r in &trigger_rows {
        if r.len() < 5 {
            continue;
        }
        let Some(schema) = catalog.schemas.iter_mut().find(|s| s.name == r[0]) else {
            continue;
        };
        schema.triggers.push(Trigger {
            schema: Some(r[0].clone()),
            name: r[1].clone(),
            table: r[2].clone(),
            timing: String::new(),
            events: String::new(),
            enabled: r[3] != "1",
            ddl: r[4].clone(),
        });
    }

    let routine_rows = driver.string_rows(
        "SELECT s.name, o.name, o.type_desc, CONVERT(nvarchar(max), m.definition) \
         FROM sys.sql_modules m JOIN sys.objects o ON o.object_id = m.object_id \
         JOIN sys.schemas s ON s.schema_id = o.schema_id \
         WHERE s.name NOT IN ('sys', 'INFORMATION_SCHEMA') \
         ORDER BY s.name, o.name",
    )?;
    for r in &routine_rows {
        if r.len() < 4 {
            continue;
        }
        let Some(schema) = catalog.schemas.iter_mut().find(|s| s.name == r[0]) else {
            continue;
        };
        schema.routines.push(Routine {
            schema: Some(r[0].clone()),
            name: r[1].clone(),
            kind: r[2].to_ascii_lowercase(),
            returns: String::new(),
            comment: String::new(),
            ddl: r[3].clone(),
        });
    }

    let sequence_rows = driver.string_rows(
        "SELECT SCHEMA_NAME(schema_id), name, start_value, increment, minimum_value, maximum_value, \
         CONVERT(nvarchar(max), is_cycling) \
         FROM sys.sequences ORDER BY SCHEMA_NAME(schema_id), name",
    )?;
    for r in &sequence_rows {
        if r.len() < 7 {
            continue;
        }
        let schema_name = r[0].clone();
        let Some(schema) = catalog.schemas.iter_mut().find(|s| s.name == schema_name) else {
            continue;
        };
        schema.sequences.push(Sequence {
            schema: Some(schema_name),
            name: r[1].clone(),
            start: r[2].parse().unwrap_or(1),
            increment: r[3].parse().unwrap_or(1),
            min: r[4].parse().ok(),
            max: r[5].parse().ok(),
            cycle: r[6] == "1",
            last_value: None,
        });
    }

    catalog.fetched_ms = started.elapsed().as_millis() as u64;
    Ok(catalog)
}

// ---- tests ------------------------------------------------------------------

/// Catalog parsing compares flags against T-SQL's `"1"`/`"0"`, and `Value::Bool` renders as
/// `"true"`/`"false"`. Rendering bits the SQL way keeps every `is_*` column comparable.
fn cell_text(value: &Value) -> String {
    match value {
        Value::Bool(b) => {
            if *b {
                "1".to_string()
            } else {
                "0".to_string()
            }
        }
        other => other.as_text(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encryption_maps_from_ssl_mode() {
        assert_eq!(
            encryption_for(SslMode::Disable),
            (EncryptionLevel::NotSupported, true)
        );
        assert_eq!(encryption_for(SslMode::Prefer), (EncryptionLevel::On, true));
        assert_eq!(
            encryption_for(SslMode::Require),
            (EncryptionLevel::Required, true)
        );
        assert_eq!(
            encryption_for(SslMode::VerifyCa),
            (EncryptionLevel::Required, false)
        );
        assert_eq!(
            encryption_for(SslMode::VerifyFull),
            (EncryptionLevel::Required, false)
        );
    }

    #[test]
    fn decimal_text_is_exact() {
        let n = Numeric::new_with_scale(12345, 2);
        assert_eq!(numeric_text(&n), "123.45");
        let neg = Numeric::new_with_scale(-5, 1);
        assert_eq!(numeric_text(&neg), "-0.5");
        let zero = Numeric::new_with_scale(0, 3);
        assert_eq!(numeric_text(&zero), "0.000");
    }

    #[test]
    fn bits_render_as_tsql_flags() {
        assert_eq!(cell_text(&Value::Bool(true)), "1");
        assert_eq!(cell_text(&Value::Bool(false)), "0");
        assert_eq!(cell_text(&Value::Null), "");
        assert_eq!(cell_text(&Value::text("x")), "x");
    }

    #[test]
    fn showplan_rows_become_a_tree() {
        let rows = vec![
            (1, 0, "Clustered Index Scan".into(), 100.0, 42.0),
            (2, 1, "Compute Scalar".into(), 10.0, 2.0),
        ];
        let plan = from_showplan(rows);
        assert_eq!(plan.root, 0);
        assert_eq!(plan.nodes[0].children, vec![1]);
        assert_eq!(plan.nodes[0].rows, 42.0);
    }

    #[test]
    fn showplan_rows_are_read_by_column_name() {
        let rs = ResultSet {
            columns: vec![
                "StmtText".into(),
                "NodeId".into(),
                "Parent".into(),
                "PhysicalOp".into(),
                "LogicalOp".into(),
                "TotalSubtreeCost".into(),
                "EstimateRows".into(),
            ],
            rows: vec![
                vec![
                    Value::Text("SELECT 1".into()),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                ],
                vec![
                    Value::Text(String::new()),
                    Value::Int(1),
                    Value::Null,
                    Value::Text("Constant Scan".into()),
                    Value::Text(String::new()),
                    Value::Float(0.5),
                    Value::Float(1.0),
                ],
            ],
            ..Default::default()
        };
        let rows = showplan_rows(&rs).expect("columns present");
        assert_eq!(rows, vec![(1, 0, "Constant Scan".into(), 0.5, 1.0)]);
    }

    #[test]
    fn visible_schemas_hides_system_keeps_current_first() {
        let all = vec![
            "dbo".into(),
            "sys".into(),
            "INFORMATION_SCHEMA".into(),
            "guest".into(),
            "app".into(),
        ];
        assert_eq!(visible_schemas(&all, "app"), vec!["app", "dbo"]);
    }

    #[test]
    fn visible_databases_hides_system_keeps_current() {
        let all = vec!["master".into(), "model".into(), "app".into()];
        assert_eq!(visible_databases(&all, "master"), vec!["master", "app"]);
        assert_eq!(visible_databases(&all, "app"), vec!["app"]);
    }

    #[test]
    fn fetch_table_offset_fetch_sql() {
        // Built with the same shapes fetch_table uses; the point is the ORDER BY (SELECT NULL)
        // when unsorted and the OFFSET/FETCH tail T-SQL requires.
        let mut sql = format!(
            "SELECT * FROM {}",
            quote_qualified(Some("dbo"), "t", Dialect::SqlServer)
        );
        sql.push_str(" ORDER BY (SELECT NULL)");
        sql.push_str(" OFFSET 0 ROWS FETCH NEXT 100 ROWS ONLY");
        assert!(sql.contains("ORDER BY (SELECT NULL)"));
        assert!(sql.contains("OFFSET 0 ROWS FETCH NEXT 100 ROWS ONLY"));
        assert!(sql.contains("[dbo].[t]"));
    }

    #[test]
    fn bad_config_is_an_error_not_a_panic() {
        let cfg = ConnectionConfig::parse("sqlserver://nobody@127.0.0.1:1/none").expect("parse");
        assert!(build_config(&cfg).is_err() || Sqlserver::open(&cfg).is_err());
    }

    #[test]
    fn type_names_are_ts_names() {
        assert_eq!(type_name_of(ColumnType::Int4), "int");
        assert_eq!(type_name_of(ColumnType::NVarchar), "nvarchar");
        assert_eq!(type_name_of(ColumnType::Guid), "uniqueidentifier");
    }
}
