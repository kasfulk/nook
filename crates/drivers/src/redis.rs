//! Redis driver: a non-SQL engine behind the sync [`Driver`] trait.
//!
//! The query editor tab is a RESP command console ([`Redis::run`]): one input line is
//! tokenized and executed, its reply decoded into a one-column grid. The catalog is a
//! single `keys` table in the selected `db{n}` schema, paged with SCAN. Everything
//! SQL-shaped refuses through the trait's `dialect() == None` defaults.

use std::time::{Duration, Instant};

use nook_core::{ConnectionConfig, Dialect, DriverKind, Error, Result, Value};
use nook_model::{
    Catalog, Column, DbProcess, DbUser, ResultSet, RowWrite, Schema, ServerInfo, Table, TableKind,
};
use redis::{Connection, RedisResult, Value as RedisValue};

use crate::Driver;

pub struct Redis {
    cfg: ConnectionConfig,
    conn: Connection,
    database: u8,
    pid: Option<u32>,
}

const PREVIEW_BYTES: usize = 200;
/// Keys a catalog pass looks at to name the hash tables. A full SCAN of a large keyspace would cost
/// more than listing it is worth; `ponytail:` the first 2,000 keys name up to 50 prefixes, and a
/// prefix living past them needs `SCAN MATCH` from the console.
const PREFIX_SCAN_KEYS: usize = 2_000;
/// Hash tables one catalog may list. A keyspace with a prefix per tenant would otherwise turn the
/// sidebar into a wall.
const MAX_HASH_TABLES: usize = 50;
const SCAN_COUNT: u64 = 1000;
const PREVIEW_ITEMS: usize = 3;

const READ_COMMANDS: &[&str] = &[
    "GET",
    "MGET",
    "HGETALL",
    "HGET",
    "HKEYS",
    "HVALS",
    "LRANGE",
    "LINDEX",
    "LLEN",
    "SCARD",
    "SMEMBERS",
    "ZRANGE",
    "ZCARD",
    "TTL",
    "PTTL",
    "TYPE",
    "STRLEN",
    "EXISTS",
    "KEYS",
    "SCAN",
    "DBSIZE",
    "INFO",
    "CONFIG",
    "CLIENT",
    "PING",
    "TIME",
    "ACL",
    "MEMORY",
    "OBJECT",
    "GETRANGE",
    "SUBSTR",
    "LPOS",
    "HLEN",
    "ZCOUNT",
    "HRANDFIELD",
    "ZRANDMEMBER",
    "RANDOMKEY",
    "SELECT",
    "ECHO",
    "AUTH",
    "QUIT",
    "HELLO",
];

/// Whether a console command is allowed on a read-only profile: the allowlisted read verbs
/// (plus the connection-management verbs that change no key). `CONFIG`, `CLIENT` and `ACL`
/// are allowed only for their read subcommands — `CONFIG SET` and `ACL SETUSER` refuse.
fn is_read_command(cmd: &str, args: &[String]) -> bool {
    let verb = cmd.to_ascii_uppercase();
    let arg1 = args
        .get(1)
        .map(|a| a.to_ascii_uppercase())
        .unwrap_or_default();
    let _arg2 = args
        .get(2)
        .map(|a| a.to_ascii_uppercase())
        .unwrap_or_default();
    match verb.as_str() {
        "CONFIG" => arg1 == "GET",
        "CLIENT" | "ACL" => {
            matches!(
                arg1.as_str(),
                "LIST" | "ID" | "INFO" | "USERS" | "GETUSER" | "WHOAMI" | "LOG"
            )
        }
        "MEMORY" => arg1 == "USAGE",
        "OBJECT" => matches!(arg1.as_str(), "ENCODING" | "TYPE" | "IDLETIME" | "FREQ"),
        _ => READ_COMMANDS.contains(&verb.as_str()),
    }
}

fn describe(error: &redis::RedisError, cfg: Option<&ConnectionConfig>) -> String {
    let _ = cfg;
    error.to_string()
}

/// Percent-encode the unreserved set, so credentials survive the URL parse.
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn redis_url(cfg: &ConnectionConfig, tls: bool, database: u8) -> String {
    let (host, port) = cfg.target();
    let scheme = if tls { "rediss" } else { "redis" };
    let credentials = if cfg.user.is_empty() && cfg.password.is_none() {
        String::new()
    } else {
        let user = url_encode(&cfg.user);
        let pass = url_encode(cfg.password.as_deref().unwrap_or(""));
        if cfg.user.is_empty() {
            format!(":{pass}@")
        } else if cfg.password.is_none() {
            format!("{user}@")
        } else {
            format!("{user}:{pass}@")
        }
    };
    format!("{scheme}://{credentials}{host}:{port}/{database}")
}

fn db_index(cfg: &ConnectionConfig) -> Result<u8> {
    let raw = cfg.database.trim();
    if raw.is_empty() {
        return Ok(0);
    }
    raw.parse::<u8>()
        .map_err(|_| Error::config(format!("redis database '{raw}' is not a number (0-255)")))
}

// ponytail: `Prefer` tries plain first. A TLS ClientHello against a plain Redis wedges the
// handshake (the server replies with an inline error and keeps the socket open), so the
// upgrade path is: plain failure -> TLS. `Require`/`Verify*` still connect with TLS directly.

fn connect(cfg: &ConnectionConfig, database: u8) -> Result<Connection> {
    let timeout = Duration::from_secs(cfg.connect_timeout_s.clamp(1, 300));
    let host_port = format!("{}:{}", cfg.target().0, cfg.target().1);
    let open = |tls: bool| -> std::result::Result<Connection, redis::RedisError> {
        let url = redis_url(cfg, tls, database);
        let client = redis::Client::open(url.as_str())?;
        client.get_connection_with_timeout(timeout)
    };
    match cfg.ssl {
        nook_core::SslMode::Disable => open(false)
            .map_err(|e| Error::connect(format!("{host_port}: {}", describe(&e, Some(cfg))))),
        nook_core::SslMode::Prefer => match open(false) {
            Ok(conn) => Ok(conn),
            Err(_) => open(true)
                .map_err(|e| Error::connect(format!("{host_port}: {}", describe(&e, Some(cfg))))),
        },
        _ => open(true)
            .map_err(|e| Error::connect(format!("{host_port}: {}", describe(&e, Some(cfg))))),
    }
}

/// Tokenize one console line into RESP command arguments.
///
/// Single and double quotes group one argument; a backslash escapes the next character
/// (`\n`, `\t`, `\r`, `\\`, `\"`, `\'` and `\;` are the named ones, any other escaped
/// character stands for itself). `;` is an ordinary character, so `SET a b;c` stores
/// `b;c`. A bare `--` ends argument processing and is not sent: everything after it is
/// one literal argument each, with no quote or escape processing — the REPL's `--`
/// terminator for values that would otherwise read as options.
/// The `hash:<prefix>` grid's columns: one row per hash field.
const HASH_COLUMNS: [&str; 3] = ["key", "field", "value"];

/// Compare-and-swap for one hash field. `ARGV[2]` is the value the grid read, `ARGV[3]` the new
/// one, and `ARGV[4]` is `1` when the old value was NULL — a missing field then, which HGET reports
/// as `false` rather than as an empty string. Redis runs this atomically, so the read the user saw
/// and the write cannot be split by another client.
const HASH_CAS: &str = r#"
local cur = redis.call('HGET', KEYS[1], ARGV[1])
if ARGV[4] == '1' then
  if cur ~= false then return 0 end
else
  if cur ~= ARGV[2] then return 0 end
end
redis.call('HSET', KEYS[1], ARGV[1], ARGV[3])
return 1
"#;

/// Quote one command argument the way [`tokenize`] reads it back: bare when it has no space or
/// quote, double-quoted with escapes otherwise. What a preview and a dump script show is what the
/// console would run.
fn arg_quote(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|c| c.is_whitespace() || c == '"' || c == '\\' || c == '\'')
    {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for c in arg.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn tokenize(line: &str) -> Result<Vec<String>> {
    let chars: Vec<char> = line.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '-' && chars.get(i + 1) == Some(&'-') {
            let after = chars.get(i + 2);
            if after.is_none() || after.map(|c| c.is_whitespace()).unwrap_or(false) {
                i += 2;
                while i < chars.len() {
                    if chars[i].is_whitespace() {
                        i += 1;
                        continue;
                    }
                    let mut arg = String::new();
                    while i < chars.len() && !chars[i].is_whitespace() {
                        arg.push(chars[i]);
                        i += 1;
                    }
                    out.push(arg);
                }
                return Ok(out);
            }
        }
        let mut arg = String::new();
        let mut in_single = false;
        let mut in_double = false;
        while i < chars.len() {
            let c = chars[i];
            if in_single {
                if c == '\\' {
                    if let Some(n) = chars.get(i + 1) {
                        match n {
                            'n' => arg.push('\n'),
                            't' => arg.push('\t'),
                            'r' => arg.push('\r'),
                            '\\' => arg.push('\\'),
                            '\'' => arg.push('\''),
                            _ => arg.push(*n),
                        }
                        i += 2;
                        continue;
                    }
                }
                if c == '\'' {
                    in_single = false;
                } else {
                    arg.push(c);
                }
                i += 1;
                continue;
            }
            if in_double {
                if c == '"' {
                    in_double = false;
                    i += 1;
                    continue;
                }
                if c == '\\' {
                    if let Some(n) = chars.get(i + 1) {
                        match n {
                            'n' => arg.push('\n'),
                            't' => arg.push('\t'),
                            'r' => arg.push('\r'),
                            '\\' => arg.push('\\'),
                            '"' => arg.push('"'),
                            '\'' => arg.push('\''),
                            _ => arg.push(*n),
                        }
                        i += 2;
                        continue;
                    }
                }
                arg.push(c);
                i += 1;
                continue;
            }
            if c.is_whitespace() {
                break;
            }
            if c == '\'' {
                in_single = true;
                i += 1;
                continue;
            }
            if c == '"' {
                in_double = true;
                i += 1;
                continue;
            }
            if c == '\\' {
                if let Some(n) = chars.get(i + 1) {
                    match n {
                        'n' => arg.push('\n'),
                        't' => arg.push('\t'),
                        'r' => arg.push('\r'),
                        '\\' => arg.push('\\'),
                        _ => arg.push(*n),
                    }
                    i += 2;
                    continue;
                }
            }
            arg.push(c);
            i += 1;
        }
        if in_single || in_double {
            return Err(Error::query("unterminated quoted argument in the command"));
        }
        out.push(arg);
    }
    Ok(out)
}

/// Decode one reply value into grid cells. Scalar replies are one row; arrays become one
/// column with one row per element (nested values render as compact JSON); maps render as
/// one JSON cell. Bulk strings that are not valid UTF-8 ride as raw bytes.
fn value_to_cells(v: &RedisValue) -> Result<Vec<Vec<Value>>> {
    Ok(match v {
        RedisValue::Nil => vec![vec![Value::Null]],
        RedisValue::Int(n) => vec![vec![Value::Int(*n)]],
        RedisValue::Double(d) => vec![vec![Value::Float(*d)]],
        RedisValue::Boolean(b) => vec![vec![Value::Bool(*b)]],
        RedisValue::SimpleString(s) => vec![vec![Value::Text(s.clone())]],
        RedisValue::Okay => vec![vec![Value::Text("OK".into())]],
        RedisValue::BulkString(bytes) => match String::from_utf8(bytes.clone()) {
            Ok(s) => vec![vec![Value::Text(s)]],
            Err(_) => vec![vec![Value::Bytes(bytes.clone())]],
        },
        RedisValue::Array(items) | RedisValue::Set(items) => {
            if items.is_empty() {
                // An empty array is zero rows; columns are the caller's, not this mapper's.
                return Ok(vec![]);
            }
            items
                .iter()
                .map(|item| Ok(vec![cell_of(item)]))
                .collect::<Result<Vec<_>>>()?
        }
        RedisValue::Map(pairs) => {
            let mut obj = serde_json::Map::new();
            for (k, v) in pairs {
                obj.insert(json_key(k), json_cell(v));
            }
            vec![vec![Value::Json(
                serde_json::Value::Object(obj).to_string(),
            )]]
        }
        RedisValue::Attribute { data, .. } => vec![vec![cell_of(data)]],
        RedisValue::BigNumber(s) => vec![vec![Value::Text(s.to_string())]],
        RedisValue::VerbatimString { text, .. } => vec![vec![Value::Text(text.clone())]],
        RedisValue::Push { data, .. } => {
            if data.is_empty() {
                vec![vec![Value::Null]]
            } else {
                vec![vec![cell_of(&data[0])]]
            }
        }
        RedisValue::ServerError(err) => {
            return Err(Error::query(err.to_string()));
        }
        _ => vec![vec![Value::Null]],
    })
}

fn cell_of(v: &RedisValue) -> Value {
    match v {
        RedisValue::Nil => Value::Null,
        RedisValue::Int(n) => Value::Int(*n),
        RedisValue::Double(d) => Value::Float(*d),
        RedisValue::Boolean(b) => Value::Bool(*b),
        RedisValue::SimpleString(s) => Value::Text(s.clone()),
        RedisValue::Okay => Value::Text("OK".into()),
        RedisValue::BulkString(bytes) => match String::from_utf8(bytes.clone()) {
            Ok(s) => Value::Text(s),
            Err(_) => Value::Bytes(bytes.clone()),
        },
        RedisValue::BigNumber(s) => Value::Text(s.to_string()),
        RedisValue::VerbatimString { text, .. } => Value::Text(text.clone()),
        RedisValue::Attribute { data, .. } => cell_of(data),
        _ => Value::Json(serde_json::to_string(&json_cell(v)).unwrap_or_default()),
    }
}

fn json_key(v: &RedisValue) -> String {
    match v {
        RedisValue::BulkString(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        RedisValue::SimpleString(s) => s.clone(),
        RedisValue::Int(n) => n.to_string(),
        other => format!("{other:?}"),
    }
}

fn json_cell(v: &RedisValue) -> serde_json::Value {
    match v {
        RedisValue::Nil => serde_json::Value::Null,
        RedisValue::Int(n) => serde_json::Value::Number((*n).into()),
        RedisValue::Double(d) => serde_json::Number::from_f64(*d)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        RedisValue::Boolean(b) => serde_json::Value::Bool(*b),
        RedisValue::BulkString(bytes) => {
            serde_json::Value::String(String::from_utf8_lossy(bytes).into_owned())
        }
        RedisValue::SimpleString(s) => serde_json::Value::String(s.clone()),
        RedisValue::Okay => serde_json::Value::String("OK".into()),
        RedisValue::BigNumber(s) => serde_json::Value::String(s.to_string()),
        RedisValue::VerbatimString { text, .. } => serde_json::Value::String(text.clone()),
        RedisValue::Array(items) | RedisValue::Set(items) => {
            serde_json::Value::Array(items.iter().map(json_cell).collect())
        }
        RedisValue::Map(pairs) => {
            let mut obj = serde_json::Map::new();
            for (k, v) in pairs {
                obj.insert(json_key(k), json_cell(v));
            }
            serde_json::Value::Object(obj)
        }
        RedisValue::Attribute { data, .. } => json_cell(data),
        RedisValue::Push { data, .. } => {
            serde_json::Value::Array(data.iter().map(json_cell).collect())
        }
        RedisValue::ServerError(err) => serde_json::Value::String(err.to_string()),
        _ => serde_json::Value::Null,
    }
}

fn result_for(v: &RedisValue, elapsed_ms: f64) -> Result<ResultSet> {
    let rows = value_to_cells(v)?;
    let (columns, column_types) = match rows.first() {
        Some(row) => {
            let t = row
                .first()
                .map(|c| c.type_name().to_string())
                .unwrap_or_default();
            (vec!["value".into()], vec![t])
        }
        None => (vec!["value".into()], vec!["text".into()]),
    };
    Ok(ResultSet {
        columns,
        column_types,
        rows,
        affected: 0,
        last_insert_id: None,
        elapsed_ms,
        notices: Vec::new(),
        truncated: false,
    })
}

fn parse_info(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            out.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    out
}

fn info_get<'a>(rows: &'a [(String, String)], key: &str) -> Option<&'a str> {
    rows.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn parse_keyspace(text: &str) -> Vec<(String, i64)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        let Some(rest) = line.strip_prefix("db") else {
            continue;
        };
        let Some((name, rest)) = rest.split_once(':') else {
            continue;
        };
        if let Ok(_n) = name.parse::<i64>() {
            let keys = rest
                .split(',')
                .find_map(|part| part.trim().strip_prefix("keys=")?.parse::<i64>().ok())
                .unwrap_or(0);
            out.push((line.split(':').next().unwrap_or(line).to_string(), keys));
        }
    }
    out
}

fn parse_client_line(line: &str, key: &str) -> String {
    for part in line.split_whitespace() {
        if let Some(v) = part.strip_prefix(&format!("{key}=")) {
            return v.to_string();
        }
    }
    String::new()
}

/// The columns of a `hash:<prefix>` grid: the key and the field together name the row, so the
/// engine's editability check (a non-empty primary key) turns editing on.
fn hash_columns() -> Vec<Column> {
    vec![
        Column {
            name: "key".into(),
            type_name: "text".into(),
            primary_key: true,
            ordinal: 1,
            ..Column::default()
        },
        Column {
            name: "field".into(),
            type_name: "text".into(),
            primary_key: true,
            ordinal: 2,
            ..Column::default()
        },
        Column {
            name: "value".into(),
            type_name: "text".into(),
            ordinal: 3,
            ..Column::default()
        },
    ]
}

impl Redis {
    pub fn open(cfg: &ConnectionConfig) -> Result<Self> {
        let database = db_index(cfg)?;
        let conn = connect(cfg, database)?;
        let mut redis = Redis {
            cfg: cfg.clone(),
            conn,
            database,
            pid: None,
        };
        redis.pid = redis
            .query::<i64>(&["CLIENT", "ID"])
            .ok()
            .filter(|n| *n > 0)
            .map(|n| n as u32);
        Ok(redis)
    }

    fn query<T: redis::FromRedisValue>(&mut self, args: &[&str]) -> RedisResult<T> {
        let mut cmd = redis::cmd(args[0]);
        for a in &args[1..] {
            cmd.arg(*a);
        }
        cmd.query(&mut self.conn)
    }

    fn query_raw(&mut self, args: &[String]) -> RedisResult<RedisValue> {
        let mut cmd = redis::Cmd::new();
        for a in args {
            cmd.arg(a);
        }
        cmd.query(&mut self.conn)
    }

    fn info(&mut self) -> Result<Vec<(String, String)>> {
        let text: String = self
            .query(&["INFO"])
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
        Ok(parse_info(&text))
    }

    fn db_label(&self) -> String {
        format!("db{}", self.database)
    }

    fn guard_read(&self, args: &[String]) -> Result<()> {
        if !self.cfg.read_only {
            return Ok(());
        }
        if let Some(cmd) = args.first() {
            if is_read_command(cmd, args) {
                return Ok(());
            }
        }
        Err(Error::query(
            "read-only profile: only read commands are allowed",
        ))
    }

    fn execute(&mut self, args: &[String], limit: usize) -> Result<ResultSet> {
        self.guard_read(args)?;
        let started = Instant::now();
        let value = self
            .query_raw(args)
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let mut rs = result_for(&value, elapsed_ms)?;
        if rs.rows.len() > limit.max(1) {
            rs.rows.truncate(limit.max(1));
            rs.truncated = true;
        }
        Ok(rs)
    }

    fn scan_keys(&mut self, offset: usize, limit: usize) -> Result<Vec<String>> {
        let mut keys: Vec<String> = Vec::new();
        let mut cursor = "0".to_string();
        loop {
            let (next, batch): (String, Vec<String>) = {
                let mut cmd = redis::cmd("SCAN");
                cmd.arg(&cursor).arg("COUNT").arg(SCAN_COUNT);
                cmd.query(&mut self.conn)
                    .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?
            };
            for key in batch {
                if keys.len() < offset + limit {
                    keys.push(key);
                }
            }
            if cursor == "0" && keys.len() >= offset + limit {
                break;
            }
            cursor = next;
            if cursor == "0" {
                break;
            }
        }
        if keys.len() > offset {
            keys.drain(..offset);
        } else {
            keys.clear();
        }
        Ok(keys)
    }

    fn key_type(&mut self, key: &str) -> Result<String> {
        self.query(&["TYPE", key])
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))
    }

    /// One SCAN page, optionally narrowed by `MATCH`. Returns the next cursor and the batch.
    fn scan_page(&mut self, cursor: &str, pattern: Option<&str>) -> Result<(String, Vec<String>)> {
        let mut cmd = redis::cmd("SCAN");
        cmd.arg(cursor).arg("COUNT").arg(SCAN_COUNT);
        if let Some(p) = pattern {
            cmd.arg("MATCH").arg(p);
        }
        cmd.query(&mut self.conn)
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))
    }

    /// The hash prefixes this keyspace shows: every `prefix:` a scanned key carries, sorted, capped.
    fn hash_prefixes(&mut self) -> Result<Vec<String>> {
        let mut prefixes: Vec<String> = Vec::new();
        let mut cursor = "0".to_string();
        let mut seen = 0usize;
        loop {
            let (next, batch) = self.scan_page(&cursor, None)?;
            seen += batch.len();
            for key in &batch {
                if let Some((head, _)) = key.rsplit_once(':') {
                    let prefix = format!("{head}:");
                    if prefixes.len() < MAX_HASH_TABLES && !prefixes.contains(&prefix) {
                        prefixes.push(prefix);
                    }
                }
            }
            cursor = next;
            if cursor == "0" || seen >= PREFIX_SCAN_KEYS {
                break;
            }
        }
        prefixes.sort();
        Ok(prefixes)
    }

    /// The `hash:<prefix>` table's rows: one per hash field, keyed by the key and the field.
    fn hash_rows(&mut self, prefix: &str, limit: usize, offset: usize) -> Result<ResultSet> {
        let started = Instant::now();
        let limit = limit.max(1);
        let want = offset.saturating_add(limit).saturating_add(1);
        let pattern = format!("{prefix}*");
        let mut all: Vec<Vec<Value>> = Vec::new();
        let mut cursor = "0".to_string();
        'scan: loop {
            let (next, batch) = self.scan_page(&cursor, Some(&pattern))?;
            for key in batch {
                if all.len() >= want {
                    break 'scan;
                }
                if self.key_type(&key)? != "hash" {
                    continue;
                }
                let pairs: Vec<(String, String)> = self
                    .query(&["HGETALL", key.as_str()])
                    .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
                for (field, value) in pairs {
                    all.push(vec![
                        Value::Text(key.clone()),
                        Value::Text(field),
                        Value::Text(value),
                    ]);
                    if all.len() >= want {
                        break;
                    }
                }
            }
            if next == "0" {
                break;
            }
            cursor = next;
        }
        let truncated = all.len() > offset + limit;
        let rows: Vec<Vec<Value>> = all.into_iter().skip(offset).take(limit).collect();
        Ok(ResultSet {
            columns: HASH_COLUMNS.iter().map(|c| (*c).to_string()).collect(),
            column_types: vec!["text".into(), "text".into(), "text".into()],
            rows,
            affected: 0,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            truncated,
            ..ResultSet::default()
        })
    }

    /// Total hash fields behind one prefix, bounded by the keys scanned.
    fn hash_count(&mut self, prefix: &str) -> Result<u64> {
        let pattern = format!("{prefix}*");
        let mut total: u64 = 0;
        let mut cursor = "0".to_string();
        loop {
            let (next, batch) = self.scan_page(&cursor, Some(&pattern))?;
            for key in batch {
                if self.key_type(&key)? != "hash" {
                    continue;
                }
                let len: i64 = self
                    .query(&["HLEN", key.as_str()])
                    .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
                total = total.saturating_add(len.max(0) as u64);
            }
            if next == "0" {
                break;
            }
            cursor = next;
        }
        Ok(total)
    }

    /// The key and field a hash write names, from its primary-key cells.
    fn hash_identity(write: &RowWrite, pk: &[(String, Value)]) -> Result<(String, String)> {
        let cell = |name: &str| pk.iter().find(|(c, _)| c == name).map(|(_, v)| v.as_text());
        let key = cell("key").ok_or_else(|| {
            Error::config(format!(
                "a hash write needs the key and field that name its row, got {}",
                write.key_label()
            ))
        })?;
        let field = cell("field").ok_or_else(|| {
            Error::config(format!(
                "a hash write needs the key and field that name its row, got {}",
                write.key_label()
            ))
        })?;
        Ok((key, field))
    }

    /// Every write is checked against the profile first: `run` carries that guard, and this path
    /// bypasses it, so without the check a read-only profile would write through the grid.
    fn native_write_guard(&self) -> Result<()> {
        if self.cfg.read_only {
            return Err(Error::query(
                "read-only profile: only read commands are allowed",
            ));
        }
        Ok(())
    }

    /// One `HSET` that only lands when the field still holds the value the grid read.
    fn apply_set(
        &mut self,
        write: &RowWrite,
        pk: &[(String, Value)],
        changes: &[(String, Value)],
        old: &[(String, Value)],
    ) -> Result<u64> {
        let (key, field) = Self::hash_identity(write, pk)?;
        let (column, value) = changes
            .first()
            .ok_or_else(|| Error::config("a cell edit carries the column and the value it sets"))?;
        if column != "value" {
            return Err(Error::unsupported(
                "a hash field's key and name are its identity; only its value is editable",
            ));
        }
        let before = old.first().map(|(_, v)| v.clone()).unwrap_or(Value::Null);
        let null_flag = if before.is_null() { "1" } else { "0" };
        let args = vec![
            "EVAL".to_string(),
            HASH_CAS.to_string(),
            "1".to_string(),
            key,
            field,
            before.as_text(),
            value.as_text(),
            null_flag.to_string(),
        ];
        let reply = self
            .query_raw(&args)
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
        let touched: i64 = redis::from_redis_value(reply)
            .map_err(|e| Error::query(format!("EVAL reply was not an integer: {e}")))?;
        Ok(touched.max(0) as u64)
    }

    /// `HSETNX`, so an insert over an existing field is refused rather than silently overwriting it.
    fn apply_insert(&mut self, write: &RowWrite, row: &[(String, Value)]) -> Result<u64> {
        let cells: Vec<(String, Value)> = row
            .iter()
            .filter(|(c, _)| c == "key" || c == "field" || c == "value")
            .cloned()
            .collect();
        let (key, field) = Self::hash_identity(write, &cells)?;
        let value = cells
            .iter()
            .find(|(c, _)| c == "value")
            .map(|(_, v)| v.as_text())
            .unwrap_or_default();
        let touched: i64 = self
            .query(&["HSETNX", key.as_str(), field.as_str(), value.as_str()])
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
        if touched == 0 {
            return Err(Error::query(format!(
                "hash field {key} {field} already exists; reload the tab and edit that row instead"
            )));
        }
        Ok(touched.max(0) as u64)
    }

    fn apply_delete(&mut self, write: &RowWrite, pk: &[(String, Value)]) -> Result<u64> {
        let (key, field) = Self::hash_identity(write, pk)?;
        let touched: i64 = self
            .query(&["HDEL", key.as_str(), field.as_str()])
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
        Ok(touched.max(0) as u64)
    }

    /// `HSET` lines for every hash behind the prefix: one per key, all its fields at once.
    fn dump_hash(&mut self, prefix: &str) -> Result<String> {
        let pattern = format!("{prefix}*");
        let mut out = String::new();
        let mut cursor = "0".to_string();
        loop {
            let (next, batch) = self.scan_page(&cursor, Some(&pattern))?;
            for key in batch {
                if self.key_type(&key)? != "hash" {
                    continue;
                }
                let mut pairs: Vec<(String, String)> = self
                    .query(&["HGETALL", key.as_str()])
                    .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
                if pairs.is_empty() {
                    continue;
                }
                pairs.sort();
                out.push_str("HSET ");
                out.push_str(&arg_quote(&key));
                for (field, value) in pairs {
                    out.push(' ');
                    out.push_str(&arg_quote(&field));
                    out.push(' ');
                    out.push_str(&arg_quote(&value));
                }
                out.push('\n');
            }
            if next == "0" {
                break;
            }
            cursor = next;
        }
        Ok(out)
    }

    fn key_ttl(&mut self, key: &str) -> Result<i64> {
        self.query(&["TTL", key])
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))
    }

    fn key_length(&mut self, key: &str, ty: &str) -> Result<i64> {
        let cmd: &[&str] = match ty {
            "hash" => &["HLEN", key],
            "list" => &["LLEN", key],
            "set" => &["SCARD", key],
            "zset" => &["ZCARD", key],
            _ => &["STRLEN", key],
        };
        self.query(cmd)
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))
    }

    fn key_preview(&mut self, key: &str, ty: &str) -> Result<String> {
        let preview: String = match ty {
            "hash" => {
                let pairs: Vec<(String, String)> = self
                    .query(&["HGETALL", key])
                    .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
                pairs
                    .iter()
                    .take(PREVIEW_ITEMS)
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
            "list" => {
                let items: Vec<String> = self
                    .query(&["LRANGE", key, "0", "2"])
                    .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
                items.join(", ")
            }
            "set" => {
                let items: Vec<String> = self
                    .query(&["SRANDMEMBER", key, "3"])
                    .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
                items.join(", ")
            }
            "zset" => {
                let items: Vec<String> = self
                    .query(&["ZRANGE", key, "0", "2"])
                    .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
                items.join(", ")
            }
            _ => {
                let raw: Vec<u8> = self
                    .query_raw(&["GET".into(), key.into()])
                    .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))
                    .map(|v| match v {
                        RedisValue::BulkString(b) => b,
                        _ => Vec::new(),
                    })?;
                truncate_preview(&raw)
            }
        };
        Ok(preview)
    }
}

fn truncate_preview(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes).into_owned();
    if text.chars().count() > PREVIEW_BYTES {
        let mut out: String = text.chars().take(PREVIEW_BYTES).collect();
        out.push('…');
        out
    } else {
        text
    }
}

impl Driver for Redis {
    fn kind(&self) -> DriverKind {
        DriverKind::Redis
    }

    fn dialect(&self) -> Option<Dialect> {
        None
    }

    fn current_database(&self) -> Option<String> {
        Some(self.db_label())
    }

    fn server_info(&mut self) -> Result<ServerInfo> {
        let info = self.info()?;
        let version = info_get(&info, "redis_version")
            .unwrap_or("unknown")
            .to_string();
        let mode = info_get(&info, "redis_mode")
            .unwrap_or("standalone")
            .to_string();
        let uptime = info_get(&info, "uptime_in_seconds").and_then(|s| s.parse::<i64>().ok());
        let size = info_get(&info, "used_memory").and_then(|s| s.parse::<i64>().ok());
        Ok(ServerInfo {
            version: format!("Redis {version}"),
            driver: mode,
            database: Some(self.db_label()),
            host: format!("{}:{}", self.cfg.target().0, self.cfg.target().1),
            uptime_s: uptime,
            size_bytes: size,
            read_only: self.cfg.read_only,
        })
    }

    fn run(&mut self, sql: &str, limit: usize) -> Result<ResultSet> {
        let line = sql.trim();
        if line.is_empty() {
            return Err(Error::query("empty statement"));
        }
        let args = tokenize(line)?;
        if args.is_empty() {
            return Err(Error::query("empty statement"));
        }
        self.execute(&args, limit.max(1))
    }

    fn run_script(&mut self, sql: &str, limit: usize) -> Result<ResultSet> {
        if sql.trim().is_empty() {
            return Err(Error::query("empty script"));
        }
        let mut last = ResultSet::default();
        for line in sql.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let args = tokenize(trimmed)?;
            if args.is_empty() {
                continue;
            }
            last = self.execute(&args, limit.max(1))?;
        }
        Ok(last)
    }

    fn apply_rows(&mut self, plan: &[RowWrite]) -> Result<Vec<u64>> {
        self.native_write_guard()?;
        let mut touched = Vec::with_capacity(plan.len());
        for write in plan {
            let n = match write {
                RowWrite::Set {
                    pk, changes, old, ..
                } => self.apply_set(write, pk, changes, old)?,
                RowWrite::Insert { row, .. } => self.apply_insert(write, row)?,
                RowWrite::Delete { pk, .. } => self.apply_delete(write, pk)?,
            };
            touched.push(n);
        }
        Ok(touched)
    }

    fn preview_rows(&self, plan: &[RowWrite]) -> Vec<String> {
        plan.iter()
            .filter_map(|write| match write {
                RowWrite::Set { pk, changes, .. } => {
                    let (key, field) = Self::hash_identity(write, pk).ok()?;
                    let (column, value) = changes.first()?;
                    // A column other than `value` is refused at apply; the pending list still has
                    // to say what was asked for rather than show a command that will not run.
                    Some(if column == "value" {
                        format!(
                            "HSET {} {} {}",
                            arg_quote(&key),
                            arg_quote(&field),
                            arg_quote(&value.as_text())
                        )
                    } else {
                        format!(
                            "REMARK a hash field's name and key are its identity, not its {column}"
                        )
                    })
                }
                RowWrite::Insert { row, .. } => {
                    let (key, field) = Self::hash_identity(write, row).ok()?;
                    let value = row
                        .iter()
                        .find(|(c, _)| c == "value")
                        .map(|(_, v)| v.as_text())
                        .unwrap_or_default();
                    Some(format!(
                        "HSETNX {} {} {}",
                        arg_quote(&key),
                        arg_quote(&field),
                        arg_quote(&value)
                    ))
                }
                RowWrite::Delete { pk, .. } => {
                    let (key, field) = Self::hash_identity(write, pk).ok()?;
                    Some(format!("HDEL {} {}", arg_quote(&key), arg_quote(&field)))
                }
            })
            .collect()
    }

    fn dump_rows(&mut self, _schema: Option<&str>, table: &str) -> Result<String> {
        match table.strip_prefix("hash:") {
            Some(prefix) => self.dump_hash(prefix),
            None => Err(Error::unsupported(format!(
                "Redis has no values to dump for '{table}'; dump a hash:<prefix> table"
            ))),
        }
    }

    fn catalog(&mut self) -> Result<Catalog> {
        let keyspace_text: String = self
            .query(&["INFO", "keyspace"])
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
        let mut estimate: i64 = -1;
        for (name, keys) in parse_keyspace(&keyspace_text) {
            if name == self.db_label() {
                estimate = keys;
            }
        }
        if estimate < 0 {
            let size: i64 = self
                .query(&["DBSIZE"])
                .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
            estimate = size;
        }
        let info = self.info().ok();
        let driver = info
            .as_ref()
            .and_then(|rows| info_get(rows, "redis_version"))
            .map(|v| format!("Redis {v}"))
            .unwrap_or_else(|| "Redis".into());
        let columns = vec![
            Column {
                name: "key".into(),
                type_name: "text".into(),
                ordinal: 1,
                ..Column::default()
            },
            Column {
                name: "type".into(),
                type_name: "text".into(),
                ordinal: 2,
                ..Column::default()
            },
            Column {
                name: "ttl".into(),
                type_name: "integer".into(),
                ordinal: 3,
                ..Column::default()
            },
            Column {
                name: "length".into(),
                type_name: "integer".into(),
                ordinal: 4,
                ..Column::default()
            },
            Column {
                name: "preview".into(),
                type_name: "text".into(),
                ordinal: 5,
                ..Column::default()
            },
        ];
        let mut tables = vec![Table {
            schema: Some(self.db_label()),
            name: "keys".into(),
            kind: TableKind::Table,
            columns,
            row_estimate: Some(estimate),
            ..Table::default()
        }];
        for prefix in self.hash_prefixes()? {
            tables.push(Table {
                schema: Some(self.db_label()),
                name: format!("hash:{prefix}"),
                kind: TableKind::Table,
                columns: hash_columns(),
                ..Table::default()
            });
        }
        Ok(Catalog {
            driver,
            database: Some(self.db_label()),
            databases: Vec::new(),
            schemas: vec![Schema {
                name: self.db_label(),
                tables,
                ..Schema::default()
            }],
            fetched_ms: 0,
        })
    }

    fn fetch_table(
        &mut self,
        _schema: Option<&str>,
        table: &str,
        limit: usize,
        offset: usize,
        order_by: Option<&str>,
        filter: Option<&str>,
    ) -> Result<ResultSet> {
        if let Some(prefix) = table.strip_prefix("hash:") {
            if order_by.is_some_and(|o| !o.trim().is_empty())
                || filter.is_some_and(|f| !f.trim().is_empty())
            {
                return Err(Error::unsupported(
                    "scan order is the server's; filter from the console with SCAN MATCH",
                ));
            }
            return self.hash_rows(prefix, limit, offset);
        }
        if table != "keys" {
            return Err(Error::unsupported(format!(
                "Redis has no table '{table}'; the keys table and its hash:<prefix> tables are the only grids"
            )));
        }
        if order_by.is_some_and(|o| !o.trim().is_empty()) {
            return Err(Error::unsupported(
                "scan order is the server's; filter from the console with SCAN MATCH",
            ));
        }
        if filter.is_some_and(|f| !f.trim().is_empty()) {
            return Err(Error::unsupported(
                "scan order is the server's; filter from the console with SCAN MATCH",
            ));
        }
        let limit = limit.max(1);
        let started = Instant::now();
        let keys = self.scan_keys(offset, limit + 1)?;
        let truncated = keys.len() > limit;
        let mut rows: Vec<Vec<Value>> = Vec::new();
        for key in keys.into_iter().take(limit) {
            let ty = self.key_type(&key)?;
            let ttl = self.key_ttl(&key)?;
            let length = self.key_length(&key, &ty)?;
            let preview = self.key_preview(&key, &ty)?;
            rows.push(vec![
                Value::Text(key),
                Value::Text(ty),
                Value::Int(ttl),
                Value::Int(length),
                Value::Text(preview),
            ]);
        }
        Ok(ResultSet {
            columns: vec![
                "key".into(),
                "type".into(),
                "ttl".into(),
                "length".into(),
                "preview".into(),
            ],
            column_types: vec![
                "text".into(),
                "text".into(),
                "int".into(),
                "int".into(),
                "text".into(),
            ],
            rows,
            affected: 0,
            last_insert_id: None,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            notices: Vec::new(),
            truncated,
        })
    }

    fn count_rows(&mut self, _schema: Option<&str>, table: &str) -> Result<u64> {
        if let Some(prefix) = table.strip_prefix("hash:") {
            return self.hash_count(prefix);
        }
        if table != "keys" {
            return Err(Error::unsupported(format!(
                "Redis has no table '{table}'; the keys table is the only grid"
            )));
        }
        let size: i64 = self
            .query(&["DBSIZE"])
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
        Ok(size.max(0) as u64)
    }

    fn databases(&mut self) -> Result<Vec<String>> {
        let count: Option<u8> = {
            let raw: RedisValue = self
                .query_raw(&["CONFIG".into(), "GET".into(), "databases".into()])
                .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
            match raw {
                RedisValue::Array(items) if items.len() >= 2 => {
                    let v = &items[1];
                    match v {
                        RedisValue::BulkString(b) => {
                            String::from_utf8_lossy(b).trim().parse::<u8>().ok()
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        };
        let mut out: Vec<String> = Vec::new();
        if let Some(n) = count {
            for i in 0..n {
                out.push(format!("db{i}"));
            }
        } else {
            let keyspace: String = self
                .query(&["INFO", "keyspace"])
                .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
            for (name, _) in parse_keyspace(&keyspace) {
                out.push(name);
            }
        }
        if out.is_empty() {
            out.push(self.db_label());
        }
        Ok(out)
    }

    fn use_database(&mut self, database: &str) -> Result<()> {
        let n: u8 = database
            .trim()
            .trim_start_matches("db")
            .parse()
            .map_err(|_| Error::config(format!("redis database '{database}' is not a number")))?;
        if self.cfg.read_only {
            return Err(Error::query(
                "read-only profile: only read commands are allowed",
            ));
        }
        self.query::<String>(&["SELECT", &n.to_string()])
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
        self.database = n;
        Ok(())
    }

    fn backend_pid(&self) -> Option<u32> {
        self.pid
    }

    fn cancel(&mut self, pid: u64) -> Result<()> {
        self.query::<String>(&["CLIENT", "KILL", "ID", &pid.to_string()])
            .map(|_| ())
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))
    }

    fn cancel_granularity(&self) -> &'static str {
        "by closing the worker's connection; a CPU-bound script on the single-threaded server cannot be interrupted"
    }

    fn processes(&mut self) -> Result<Vec<DbProcess>> {
        let text: String = self
            .query(&["CLIENT", "LIST"])
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
        Ok(text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|line| {
                let idle: i64 = parse_client_line(line, "idle").parse().unwrap_or(0);
                let age: i64 = parse_client_line(line, "age").parse().unwrap_or(0);
                DbProcess {
                    id: parse_client_line(line, "id"),
                    user: parse_client_line(line, "user"),
                    database: parse_client_line(line, "db"),
                    host: parse_client_line(line, "addr"),
                    state: parse_client_line(line, "flags"),
                    query: parse_client_line(line, "cmd"),
                    elapsed_ms: Some(idle.saturating_mul(1000)),
                    started: if age > 0 {
                        Some(format!("{age}s"))
                    } else {
                        None
                    },
                }
            })
            .collect())
    }

    fn kill_process(&mut self, id: &str) -> Result<()> {
        if self.cfg.read_only {
            return Err(Error::query(
                "read-only profile: only read commands are allowed",
            ));
        }
        self.query::<String>(&["CLIENT", "KILL", "ID", id])
            .map(|_| ())
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))
    }

    fn variables(&mut self) -> Result<Vec<(String, String)>> {
        let raw: RedisValue = self
            .query_raw(&["CONFIG".into(), "GET".into(), "*".into()])
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
        let items: Vec<RedisValue> = match raw {
            RedisValue::Array(items) => items,
            _ => Vec::new(),
        };
        let mut out = Vec::new();
        for pair in items.chunks(2) {
            if pair.len() == 2 {
                let key = match &pair[0] {
                    RedisValue::BulkString(b) => String::from_utf8_lossy(b).into_owned(),
                    RedisValue::SimpleString(s) => s.clone(),
                    other => format!("{other:?}"),
                };
                let value = match &pair[1] {
                    RedisValue::BulkString(b) => String::from_utf8_lossy(b).into_owned(),
                    RedisValue::SimpleString(s) => s.clone(),
                    other => format!("{other:?}"),
                };
                out.push((key, value));
            }
        }
        Ok(out)
    }

    fn status(&mut self) -> Result<Vec<(String, String)>> {
        let info = self.info()?;
        Ok(info.into_iter().take(500).collect::<Vec<_>>())
    }

    fn users(&mut self) -> Result<Vec<DbUser>> {
        let raw: RedisValue = self
            .query_raw(&["ACL".into(), "LIST".into()])
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
        let items: Vec<RedisValue> = match raw {
            RedisValue::Array(items) => items,
            _ => Vec::new(),
        };
        let mut out = Vec::new();
        for item in items {
            let line = match item {
                RedisValue::BulkString(b) => String::from_utf8_lossy(&b).into_owned(),
                RedisValue::SimpleString(s) => s,
                _ => continue,
            };
            let mut fields = line.split_whitespace();
            if fields.next() != Some("user") {
                continue;
            }
            let name = fields.next().unwrap_or("").to_string();
            let rest: Vec<String> = fields.map(|s| s.to_string()).collect();
            let can_login = rest.contains(&"on".to_string());
            out.push(DbUser {
                name,
                host: String::new(),
                is_super: rest.contains(&"+@all".to_string()),
                can_login,
                expires: None,
            });
        }
        Ok(out)
    }

    fn grants(&mut self, user: &DbUser) -> Result<Vec<String>> {
        let raw: RedisValue = self
            .query_raw(&["ACL".into(), "GETUSER".into(), user.name.clone()])
            .map_err(|e| Error::query(describe(&e, Some(&self.cfg))))?;
        let mut out = Vec::new();
        let items: Vec<RedisValue> = match &raw {
            RedisValue::Map(pairs) => {
                // RESP3 shape: flat key/value pairs already decoded as a map.
                for (k, v) in pairs {
                    let key = json_key(k);
                    match key.as_str() {
                        "commands" | "keys" | "channels" | "selectors" => match v {
                            RedisValue::Array(inner) => {
                                for item in inner {
                                    out.push(json_key(item));
                                }
                            }
                            _ => out.push(json_key(v)),
                        },
                        "flags" => match v {
                            RedisValue::Array(inner) => {
                                for item in inner {
                                    out.push(json_key(item));
                                }
                            }
                            _ => out.push(json_key(v)),
                        },
                        _ => {}
                    }
                }
                return Ok(out);
            }
            RedisValue::Array(items) => items.clone(),
            _ => return Ok(out),
        };
        // RESP2 shape: alternating keys with values that may themselves be arrays.
        for pair in items.chunks(2) {
            if pair.len() != 2 {
                continue;
            }
            let key = json_key(&pair[0]);
            match key.as_str() {
                "commands" | "keys" | "channels" | "selectors" | "flags" => match &pair[1] {
                    RedisValue::Array(inner) => {
                        for item in inner {
                            out.push(json_key(item));
                        }
                    }
                    _ => out.push(json_key(&pair[1])),
                },
                _ => {}
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_arguments_read_back_as_themselves() {
        // What a preview shows and a dump writes must be a line the console would run: the quoting
        // helper and the tokenizer are two halves of one round trip.
        for arg in [
            "plain",
            "two words",
            "it's fine",
            "a \"quoted\" word",
            "back\\slash",
            "",
            "tab\there",
        ] {
            let line = format!("SET {} {}", arg_quote("key"), arg_quote(arg));
            let args = tokenize(&line).expect("quoted line tokenizes");
            assert_eq!(args[0], "SET");
            assert_eq!(args[1], "key");
            assert_eq!(args[2], arg, "round trip of {arg:?} through {line:?}");
        }
    }

    #[test]
    fn tokenizer_quotes_escapes_and_semicolons() {
        assert_eq!(tokenize("GET nook").unwrap(), vec!["GET", "nook"]);
        assert_eq!(
            tokenize("SET  nook  \"hello world\"").unwrap(),
            vec!["SET", "nook", "hello world"]
        );
        assert_eq!(
            tokenize("SET nook 'it\\'s fine'").unwrap(),
            vec!["SET", "nook", "it's fine"]
        );
        assert_eq!(
            tokenize("SET nook \"a\\\"b\"").unwrap(),
            vec!["SET", "nook", "a\"b"]
        );
        assert_eq!(
            tokenize("SET nook \"line\\nbreak\"").unwrap(),
            vec!["SET", "nook", "line\nbreak"]
        );
        assert_eq!(
            tokenize("SET nook b;c").unwrap(),
            vec!["SET", "nook", "b;c"]
        );
        assert_eq!(tokenize("PING").unwrap(), vec!["PING"]);
        assert!(tokenize("SET nook \"unterminated").is_err());
    }

    #[test]
    fn tokenizer_double_dash_terminator() {
        assert_eq!(
            tokenize("SET nook -- --flag value").unwrap(),
            vec!["SET", "nook", "--flag", "value"]
        );
        assert_eq!(tokenize("PING --").unwrap(), vec!["PING"]);
    }

    #[test]
    fn reply_mapping_scalars() {
        let rs = result_for(&RedisValue::Okay, 1.0).unwrap();
        assert_eq!(rs.rows, vec![vec![Value::Text("OK".into())]]);
        let rs = result_for(&RedisValue::SimpleString("4".into()), 1.0).unwrap();
        assert_eq!(rs.rows, vec![vec![Value::Text("4".into())]]);
        let rs = result_for(&RedisValue::Int(7), 1.0).unwrap();
        assert_eq!(rs.rows, vec![vec![Value::Int(7)]]);
        let rs = result_for(&RedisValue::Double(1.5), 1.0).unwrap();
        assert_eq!(rs.rows, vec![vec![Value::Float(1.5)]]);
        let rs = result_for(&RedisValue::Nil, 1.0).unwrap();
        assert_eq!(rs.rows, vec![vec![Value::Null]]);
        let rs = result_for(&RedisValue::BulkString(b"\xff\xfe".to_vec()), 1.0).unwrap();
        assert_eq!(rs.rows, vec![vec![Value::Bytes(vec![0xff, 0xfe])]]);
        let rs = result_for(&RedisValue::Array(vec![]), 1.0).unwrap();
        assert!(rs.rows.is_empty());
        assert_eq!(rs.columns, vec!["value"]);
    }

    #[test]
    fn reply_mapping_arrays_rows_and_nested_json() {
        let rs = result_for(
            &RedisValue::Array(vec![
                RedisValue::BulkString(b"a".to_vec()),
                RedisValue::BulkString(b"b".to_vec()),
            ]),
            1.0,
        )
        .unwrap();
        assert_eq!(
            rs.rows,
            vec![vec![Value::Text("a".into())], vec![Value::Text("b".into())]]
        );
        let rs = result_for(
            &RedisValue::Array(vec![RedisValue::Array(vec![RedisValue::Int(1)])]),
            1.0,
        )
        .unwrap();
        assert!(matches!(rs.rows[0][0], Value::Json(_)));
        let rs = result_for(
            &RedisValue::Map(vec![(
                RedisValue::BulkString(b"k".to_vec()),
                RedisValue::BulkString(b"v".to_vec()),
            )]),
            1.0,
        )
        .unwrap();
        assert!(matches!(rs.rows[0][0], Value::Json(_)));
        assert!(rs.rows[0][0].as_text().contains("\"k\":\"v\""));
    }

    #[test]
    fn read_allowlist_decisions() {
        assert!(is_read_command("GET", &["GET".into(), "k".into()]));
        assert!(is_read_command("get", &["get".into(), "k".into()]));
        assert!(is_read_command("INFO", &["INFO".into()]));
        assert!(is_read_command(
            "CONFIG",
            &["CONFIG".into(), "GET".into(), "*".into()]
        ));
        assert!(is_read_command("CLIENT", &["CLIENT".into(), "LIST".into()]));
        assert!(is_read_command(
            "ACL",
            &["ACL".into(), "GETUSER".into(), "default".into()]
        ));
        assert!(!is_read_command(
            "SET",
            &["SET".into(), "k".into(), "v".into()]
        ));
        assert!(!is_read_command("DEL", &["DEL".into(), "k".into()]));
        assert!(!is_read_command(
            "CONFIG",
            &[
                "CONFIG".into(),
                "SET".into(),
                "maxmemory".into(),
                "1".into()
            ]
        ));
        assert!(!is_read_command(
            "CLIENT",
            &["CLIENT".into(), "KILL".into(), "ID".into(), "1".into()]
        ));
        assert!(!is_read_command("BOGUS", &["BOGUS".into()]));
    }

    #[test]
    fn info_and_keyspace_parsing() {
        let rows = parse_info(
            "# Server\r\nredis_version:8.10.2\r\nunused_line\r\ndb0:keys=1,expires=0\r\n",
        );
        assert!(info_get(&rows, "redis_version").is_some());
        let ks = parse_keyspace("db0:keys=5,expires=2,avg_ttl=100\ndb1:keys=2,expires=0\n");
        assert_eq!(ks.len(), 2);
    }

    #[test]
    fn db_index_parsing() {
        let mut cfg = ConnectionConfig::new("r", DriverKind::Redis);
        cfg.database = String::new();
        assert_eq!(db_index(&cfg).unwrap(), 0);
        cfg.database = "2".into();
        assert_eq!(db_index(&cfg).unwrap(), 2);
        cfg.database = "db2".into();
        assert!(db_index(&cfg).is_err());
    }
}
