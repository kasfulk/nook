//! MongoDB driver: a non-SQL engine behind the sync [`Driver`] trait.
//!
//! The query editor tab is a JSON command console ([`Mongo::run`]): one input is a single
//! run-command document (or an array of them for [`Mongo::run_script`]):
//! `{"find":"orders","filter":{"status":"open"},"limit":10}`. The catalog is `listDatabases`
//! → schemas, `listCollections` → tables, with columns sampled from the first 20 documents per
//! collection. Everything SQL-shaped refuses through the trait's `dialect() == None` defaults.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use bson::oid::ObjectId;
use bson::{doc, Bson, Document};
use mongodb::options::{ClientOptions, Credential, FindOptions, ServerAddress, Tls, TlsOptions};
use mongodb::Client;
use nook_core::{ConnectionConfig, Dialect, DriverKind, Error, Result, SslMode, Value};
use nook_model::{Catalog, Column, ResultSet, RowWrite, Schema, ServerInfo, Table, TableKind};

use crate::asyncrt::AsyncRt;
use crate::Driver;

pub struct Mongo {
    cfg: ConnectionConfig,
    rt: AsyncRt,
    client: Client,
    database: String,
    /// The raw documents behind the rows the grid holds, keyed by `<collection>|<_id>`.
    ///
    /// A grid cell carries `_id` as text, and the apply needs the typed value the server holds — an
    /// ObjectId is not its hex spelling. Keeping the fetched documents is the smallest honest way
    /// across: the edit names its row by what the page showed, and the write uses what the server
    /// stored. `ponytail:` the map is capped and cleared whole on overflow; a tab whose page fell
    /// out of it is refused with "reload the tab" rather than written by guesswork.
    rows: HashMap<String, Document>,
}

/// Documents remembered for compare-and-swap writes. A page is at most a few thousand rows; the cap
/// exists so several tabs on several collections cannot grow this without bound.
const REMEMBERED_DOCS: usize = 8_192;
/// Documents one dump walks. The same ceiling a grid read has, named where a backup can see it.
const DUMP_DOCS: i64 = 50_000;

const SAMPLE_LIMIT: i64 = 20;
const HIDDEN_DATABASES: &[&str] = &["admin", "config", "local"];

/// Read commands: the first key of a run-command document, lowercased, that changes no data.
const READ_COMMANDS: &[&str] = &[
    "find",
    "count",
    "aggregate",
    "distinct",
    "getmore",
    "hello",
    "listdatabases",
    "listcollections",
    "dbstats",
    "collstats",
    "buildinfo",
    "serverstatus",
    "killcursors",
];

/// Whether a console command document is allowed on a read-only profile.
/// The command verb is one key of the document (MongoDB run commands put exactly one
/// top-level command key first); every other key is a parameter (`filter`, `limit`, …),
/// so only that first key gates read-only mode, exactly as the plan lists the verbs.
/// Write verbs: never allowed on a read-only profile, even as a stray key after the
/// command verb (`{"find":"orders","insert":"x"}` is a refused multi-command document).
const WRITE_PREFIXES: &[&str] = &[
    "insert", "update", "delete", "drop", "create", "rename", "replace", "remove",
];

fn is_read_command(doc: &Document) -> bool {
    let mut keys = doc.keys();
    match keys.next() {
        Some(first) if READ_COMMANDS.contains(&first.to_ascii_lowercase().as_str()) => {}
        _ => return false,
    }
    for key in keys {
        let lowered = key.to_ascii_lowercase();
        if WRITE_PREFIXES.iter().any(|p| lowered.starts_with(p)) {
            return false;
        }
    }
    true
}

/// Parse one console input: a single command object or an array of them.
fn parse_commands(text: &str) -> Result<Vec<Document>> {
    let raw: serde_json::Value =
        serde_json::from_str(text).map_err(|e| Error::query(format!("invalid JSON: {e}")))?;
    match raw {
        serde_json::Value::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                out.push(command_doc(&item)?);
            }
            if out.is_empty() {
                let _ = text;
            }
            Ok(out)
        }
        serde_json::Value::Object(_) => Ok(vec![command_doc(&raw)?]),
        _ => Err(Error::query(CONSOLE_FORMAT)),
    }
}

const CONSOLE_FORMAT: &str = "MongoDB console: enter one JSON run-command document, e.g. {\"find\":\"orders\",\"filter\":{\"status\":\"open\"},\"limit\":10}, or a JSON array of them";

fn command_doc(raw: &serde_json::Value) -> Result<Document> {
    let bson =
        bson::ser::to_bson(raw).map_err(|e| Error::query(format!("invalid command: {e}")))?;
    match bson {
        Bson::Document(doc) => Ok(doc),
        _ => Err(Error::query(CONSOLE_FORMAT)),
    }
}

fn describe(error: &mongodb::error::Error) -> String {
    error.to_string()
}

fn tls_for(ssl: SslMode) -> Tls {
    match ssl {
        SslMode::Disable => Tls::Disabled,
        SslMode::Prefer => Tls::Disabled,
        SslMode::Require => Tls::Enabled(TlsOptions::default()),
        SslMode::VerifyCa | SslMode::VerifyFull => Tls::Enabled(TlsOptions::default()),
    }
}

fn client_options(cfg: &ConnectionConfig) -> Result<ClientOptions> {
    let (host, port) = cfg.target();
    let mut options = ClientOptions::default();
    options.hosts = vec![ServerAddress::Tcp {
        host,
        port: Some(port),
    }];
    options.app_name = Some("nook".into());
    options.connect_timeout = Some(Duration::from_secs(cfg.connect_timeout_s.clamp(1, 300)));
    options.server_selection_timeout =
        Some(Duration::from_secs(cfg.connect_timeout_s.clamp(1, 300)));
    options.tls = Some(tls_for(cfg.ssl));
    options.default_database = if cfg.database.is_empty() {
        None
    } else {
        Some(cfg.database.clone())
    };
    if !cfg.user.is_empty() {
        let mut credential = Credential::default();
        credential.username = Some(cfg.user.clone());
        credential.password = Some(cfg.password.clone().unwrap_or_default());
        if !cfg.database.is_empty() {
            credential.source = Some(cfg.database.clone());
        }
        options.credential = Some(credential);
    }
    Ok(options)
}

/// Render one BSON value as a grid cell.
fn bson_to_value(bson: &Bson) -> Value {
    match bson {
        Bson::Double(f) => Value::Float(*f),
        Bson::String(s) => Value::Text(s.clone()),
        Bson::Boolean(b) => Value::Bool(*b),
        Bson::Int32(i) => Value::Int(i64::from(*i)),
        Bson::Int64(i) => Value::Int(*i),
        Bson::Null => Value::Null,
        Bson::ObjectId(oid) => Value::Text(oid.to_string()),
        Bson::DateTime(dt) => Value::Timestamp(
            dt.try_to_rfc3339_string()
                .unwrap_or_else(|_| dt.to_string()),
        ),
        Bson::Decimal128(d) => Value::Text(d.to_string()),
        Bson::Binary(bin) => Value::Bytes(bin.bytes.to_vec()),
        Bson::Document(_) | Bson::Array(_) => Value::Json(bson_to_json(bson).to_string()),
        Bson::RegularExpression(_)
        | Bson::JavaScriptCode(_)
        | Bson::JavaScriptCodeWithScope(_)
        | Bson::Timestamp(_)
        | Bson::Symbol(_)
        | Bson::Undefined
        | Bson::MaxKey
        | Bson::MinKey
        | Bson::DbPointer(_) => Value::Text(bson.to_string()),
    }
}

/// Render one BSON value as JSON for a document/array cell.
fn bson_to_json(bson: &Bson) -> serde_json::Value {
    match bson {
        Bson::Double(f) => serde_json::Value::from(*f),
        Bson::String(s) => serde_json::Value::from(s.clone()),
        Bson::Boolean(b) => serde_json::Value::from(*b),
        Bson::Int32(i) => serde_json::Value::from(i64::from(*i)),
        Bson::Int64(i) => serde_json::Value::from(*i),
        Bson::Null => serde_json::Value::Null,
        Bson::ObjectId(oid) => serde_json::Value::from(oid.to_string()),
        Bson::DateTime(dt) => serde_json::Value::from(
            dt.try_to_rfc3339_string()
                .unwrap_or_else(|_| dt.to_string()),
        ),
        Bson::Decimal128(d) => serde_json::Value::from(d.to_string()),
        Bson::Binary(bin) => serde_json::Value::from(base64_encode(&bin.bytes)),
        Bson::Document(doc) => {
            let mut map = serde_json::Map::new();
            for (k, v) in doc {
                map.insert(k.clone(), bson_to_json(v));
            }
            serde_json::Value::Object(map)
        }
        Bson::Array(items) => serde_json::Value::Array(items.iter().map(bson_to_json).collect()),
        other => serde_json::Value::from(other.to_string()),
    }
}

/// BSON for one edited cell. The document the grid read is the template where it has a value, so a
/// field the server stored as `Int32` stays `Int32` and a date stays a date: the grid speaks in
/// display text, and writing that text back as a string would change the document's shape.
fn value_to_bson(value: &Value, like: Option<&Bson>) -> Bson {
    if let Some(old) = like {
        match (value, old) {
            (Value::Int(n), Bson::Int32(_)) => {
                if let Ok(i) = i32::try_from(*n) {
                    return Bson::Int32(i);
                }
            }
            (Value::Int(n), Bson::Double(_)) => return Bson::Double(*n as f64),
            (Value::Float(f), Bson::Int32(_) | Bson::Int64(_)) => {
                return Bson::Double(*f);
            }
            (Value::Timestamp(s) | Value::Date(s), Bson::DateTime(_)) => {
                if let Ok(parsed) = bson::DateTime::parse_rfc3339_str(s) {
                    return Bson::DateTime(parsed);
                }
            }
            _ => {}
        }
    }
    match value {
        Value::Null => Bson::Null,
        Value::Int(n) => Bson::Int64(*n),
        Value::UInt(n) => i64::try_from(*n)
            .map(Bson::Int64)
            .unwrap_or(Bson::Double(*n as f64)),
        Value::Float(f) => Bson::Double(*f),
        Value::Text(s) | Value::Date(s) | Value::Time(s) | Value::Timestamp(s) => {
            // Only a date cell coerces into a date: editing a *string* field whose text happens
            // to parse as RFC3339 must stay a string, or a plain edit changes the document's shape.
            match bson::DateTime::parse_rfc3339_str(s) {
                Ok(parsed) if matches!(like, Some(Bson::DateTime(_))) => Bson::DateTime(parsed),
                _ => Bson::String(s.clone()),
            }
        }
        Value::Bool(b) => Bson::Boolean(*b),
        Value::Bytes(b) => Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: b.clone(),
        }),
        Value::Json(text) => serde_json::from_str::<serde_json::Value>(text)
            .ok()
            .and_then(|json| bson::to_bson(&json).ok())
            .unwrap_or_else(|| Bson::String(text.clone())),
    }
}

/// One BSON value as extended JSON, the form a dump replays: `{"$oid": …}` keeps an ObjectId an
/// ObjectId, where the grid's display text would replay as a string.
fn ejson(bson: &Bson) -> String {
    match bson {
        Bson::Double(f) => f
            .is_finite()
            .then(|| serde_json::Number::from_f64(*f))
            .flatten()
            .map(|n| n.to_string())
            .unwrap_or_else(|| "null".into()),
        Bson::String(s) => serde_json::to_string(s).unwrap_or_default(),
        Bson::Boolean(b) => b.to_string(),
        Bson::Int32(i) => i.to_string(),
        Bson::Int64(i) => i.to_string(),
        Bson::Null => "null".into(),
        Bson::ObjectId(oid) => format!("{{\"$oid\":\"{oid}\"}}"),
        Bson::DateTime(dt) => format!(
            "{{\"$date\":\"{}\"}}",
            dt.try_to_rfc3339_string()
                .unwrap_or_else(|_| dt.to_string())
        ),
        Bson::Decimal128(d) => format!("{{\"$numberDecimal\":\"{d}\"}}"),
        Bson::Binary(bin) => format!(
            "{{\"$binary\":{{\"base64\":\"{}\",\"subType\":\"{:02x}\"}}}}",
            base64_encode(&bin.bytes),
            u8::from(bin.subtype)
        ),
        Bson::Document(doc) => ejson_doc(doc),
        Bson::Array(items) => format!(
            "[{}]",
            items.iter().map(ejson).collect::<Vec<_>>().join(",")
        ),
        other => serde_json::to_string(&other.to_string()).unwrap_or_default(),
    }
}

/// One document as an extended-JSON object, keys quoted the JSON way.
fn ejson_doc(doc: &Document) -> String {
    let mut out = String::from("{");
    for (i, (key, value)) in doc.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&serde_json::to_string(key).unwrap_or_default());
        out.push(':');
        out.push_str(&ejson(value));
    }
    out.push('}');
    out
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            u32::from(chunk[0]),
            chunk.get(1).copied().map(u32::from).unwrap_or(0),
            chunk.get(2).copied().map(u32::from).unwrap_or(0),
        ];
        let n = (b[0] << 16) | (b[1] << 8) | b[2];
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// The BSON label for one sampled value, as column type names carry it.
fn bson_type_label(bson: &Bson) -> &'static str {
    match bson {
        Bson::String(_) => "string",
        Bson::Int64(_) => "int64",
        Bson::Int32(_) => "int32",
        Bson::Double(_) => "double",
        Bson::Boolean(_) => "bool",
        Bson::DateTime(_) => "date",
        Bson::ObjectId(_) => "objectId",
        Bson::Decimal128(_) => "decimal128",
        Bson::Document(_) => "object",
        Bson::Array(_) => "array",
        Bson::Binary(_) => "binary",
        Bson::Null => "null",
        _ => "string",
    }
}

/// First-seen column order plus the first type seen per key, over one sampled batch.
fn sample_columns(docs: &[Document]) -> Vec<(String, &'static str)> {
    let mut order: Vec<String> = Vec::new();
    let mut labels: BTreeMap<String, &'static str> = BTreeMap::new();
    for doc in docs {
        for (key, value) in doc {
            if !labels.contains_key(key) {
                order.push(key.clone());
                labels.insert(key.clone(), bson_type_label(value));
            }
        }
    }
    order
        .into_iter()
        .map(|key| (key.clone(), labels[&key]))
        .collect()
}

/// Turn one run-command reply into grid rows: cursor replies widen into one row per document,
/// anything else is one row of the document's own fields.
fn reply_to_resultset(reply: &Document, elapsed_ms: f64) -> ResultSet {
    if let Ok(cursor) = reply.get_document("cursor") {
        let mut batch: Vec<Document> = Vec::new();
        if let Ok(docs) = cursor.get_array("firstBatch") {
            for item in docs {
                if let Bson::Document(doc) = item {
                    batch.push(doc.clone());
                }
            }
        }
        if batch.is_empty() {
            if let Ok(docs) = cursor.get_array("nextBatch") {
                for item in docs {
                    if let Bson::Document(doc) = item {
                        batch.push(doc.clone());
                    }
                }
            }
        }
        let cols = sample_columns(&batch);
        let columns: Vec<String> = cols.iter().map(|(k, _)| k.clone()).collect();
        let column_types: Vec<String> = cols.iter().map(|(_, t)| t.to_string()).collect();
        let rows = batch
            .iter()
            .map(|doc| {
                cols.iter()
                    .map(|(key, _)| doc.get(key).map(bson_to_value).unwrap_or(Value::Null))
                    .collect::<Vec<_>>()
            })
            .collect();
        return ResultSet {
            columns,
            column_types,
            rows,
            affected: 0,
            elapsed_ms,
            ..ResultSet::default()
        };
    }
    let mut columns: Vec<String> = Vec::new();
    let mut column_types: Vec<String> = Vec::new();
    let mut row: Vec<Value> = Vec::new();
    for (key, value) in reply {
        if key == "ok" {
            continue;
        }
        columns.push(key.clone());
        column_types.push(bson_type_label(value).to_string());
        row.push(bson_to_value(value));
    }
    ResultSet {
        columns,
        column_types,
        rows: vec![row],
        affected: 0,
        elapsed_ms,
        ..ResultSet::default()
    }
}

/// Parse the grid's `order_by` text: one identifier, optionally followed by `ASC` or `DESC`.
fn parse_sort(order_by: &str) -> Result<Document> {
    let mut parts = order_by.split_whitespace();
    let field = parts.next().ok_or_else(|| Error::query("empty sort"))?;
    let field = field.trim_matches(['"', '`', '[', ']']);
    let mut doc = Document::new();
    match parts.next() {
        None => {
            doc.insert(field, 1);
        }
        Some(dir) => {
            let dir = dir.to_ascii_lowercase();
            if parts.next().is_some() {
                return Err(Error::unsupported(format!(
                    "MongoDB sort must be one field and an optional ASC/DESC, got '{order_by}'"
                )));
            }
            match dir.as_str() {
                "asc" => {
                    doc.insert(field, 1);
                }
                "desc" => {
                    doc.insert(field, -1);
                }
                _ => {
                    return Err(Error::unsupported(format!(
                        "MongoDB sort must be one field and an optional ASC/DESC, got '{order_by}'"
                    )));
                }
            }
        }
    }
    Ok(doc)
}

impl Mongo {
    pub fn open(cfg: &ConnectionConfig) -> Result<Self> {
        let rt = AsyncRt::new()?;
        let options = client_options(cfg)?;
        // `Client::with_options` spawns a cleanup task on the ambient Tokio runtime, so it
        // must run inside the driver's own runtime — the reactor panic it raised otherwise.
        let client = rt
            .block_on(async { Client::with_options(options) })
            .map_err(|e| Error::connect(describe(&e)))?;
        let mut mongo = Mongo {
            cfg: cfg.clone(),
            rt,
            client,
            rows: HashMap::new(),
            database: if cfg.database.is_empty() {
                "test".to_string()
            } else {
                cfg.database.clone()
            },
        };
        // Force connection negotiation so a bad host fails at open, like every other driver.
        mongo.run_command_raw(doc! {"hello": 1})?;
        Ok(mongo)
    }

    fn run_command_raw(&mut self, command: Document) -> Result<Document> {
        let db = self.client.database(&self.database);
        self.rt
            .block_on(async move { db.run_command(command).await })
            .map_err(|e| Error::query(describe(&e)))
    }

    fn run_command(&mut self, command: Document) -> Result<ResultSet> {
        if self.cfg.read_only && !is_read_command(&command) {
            return Err(Error::query(
                "read-only profile: only read commands are allowed",
            ));
        }
        let started = std::time::Instant::now();
        let reply = self.run_command_raw(command)?;
        Ok(reply_to_resultset(
            &reply,
            started.elapsed().as_secs_f64() * 1000.0,
        ))
    }

    fn collection_names(&mut self) -> Result<Vec<String>> {
        let db = self.client.database(&self.database);
        self.rt
            .block_on(async move { db.list_collection_names().await })
            .map_err(|e| Error::query(describe(&e)))
    }

    fn database_names(&mut self) -> Result<Vec<String>> {
        let client = self.client.clone();
        self.rt
            .block_on(async move { client.list_database_names().await })
            .map_err(|e| Error::query(describe(&e)))
    }

    /// Keep the documents behind a page, so an apply can name its row by the typed `_id`.
    fn remember(&mut self, collection: &str, docs: &[Document]) {
        if self.rows.len() + docs.len() > REMEMBERED_DOCS {
            self.rows.clear();
        }
        for doc in docs {
            if let Some(id) = doc.get("_id") {
                let key = format!("{collection}|{}", bson_to_value(id).display());
                self.rows.insert(key, doc.clone());
            }
        }
    }

    /// The document a write names, or a refusal naming the row: a page that has moved under the tab
    /// must not be written by guesswork.
    fn raw_row(&self, write: &RowWrite, pk: &[(String, Value)]) -> Result<Document> {
        let id = pk
            .iter()
            .find(|(c, _)| c == "_id")
            .map(|(_, v)| v.clone())
            .ok_or_else(|| {
                Error::config(format!(
                    "a MongoDB write needs the document's _id; this one names {}",
                    write.key_label()
                ))
            })?;
        let key = format!("{}|{}", write.table(), id.display());
        self.rows.get(&key).cloned().ok_or_else(|| {
            Error::config(format!(
                "the row {} is no longer the one this tab read — reload the tab and edit again",
                write.key_label()
            ))
        })
    }

    /// One run-command reply's affected count, and a refusal when the server reported write errors
    /// in a reply that still says `ok: 1`.
    fn write_reply(reply: &Document) -> Result<u64> {
        if let Ok(errors) = reply.get_array("writeErrors") {
            if let Some(first) = errors.first() {
                let message = first
                    .as_document()
                    .and_then(|d| d.get_str("errmsg").ok())
                    .unwrap_or("the server refused the write")
                    .to_string();
                return Err(Error::query(format!(
                    "MongoDB refused the write: {message}"
                )));
            }
        }
        Ok(match reply.get("n") {
            Some(Bson::Int32(n)) => (*n).max(0) as u64,
            Some(Bson::Int64(n)) => (*n).max(0) as u64,
            Some(Bson::Double(n)) => (*n).max(0.0) as u64,
            _ => 0,
        })
    }

    /// Read a collection's documents whole, for a dump: never through the grid's rendered cells.
    fn find_all(&mut self, collection: &str, limit: i64) -> Result<Vec<Document>> {
        let db = self.client.database(&self.database);
        let coll = db.collection::<Document>(collection);
        let mut options = FindOptions::default();
        options.limit = Some(limit);
        self.rt
            .block_on(async move {
                let mut cursor = coll.find(Document::new()).with_options(options).await?;
                let mut docs = Vec::new();
                while cursor.advance().await? {
                    docs.push(cursor.deserialize_current()?);
                }
                Ok::<Vec<Document>, mongodb::error::Error>(docs)
            })
            .map_err(|e| Error::query(describe(&e)))
    }

    fn apply_set(
        &mut self,
        write: &RowWrite,
        pk: &[(String, Value)],
        changes: &[(String, Value)],
        old: &[(String, Value)],
    ) -> Result<u64> {
        let (column, new) = changes
            .first()
            .ok_or_else(|| Error::config("a cell edit carries the column and the value it sets"))?;
        if column == "_id" {
            return Err(Error::unsupported(
                "a document's _id is its identity and cannot be edited",
            ));
        }
        let raw = self.raw_row(write, pk)?;
        let id = raw.get("_id").cloned().unwrap_or(Bson::Null);
        let mut query = Document::new();
        query.insert("_id", id);
        // The value the grid read goes into the filter, so the write lands only on the document the
        // user was looking at — the server does the comparison, not this process. It comes from the
        // edit, never from a re-read: re-reading here compares the server against itself, and the
        // compare-and-swap would never fire on a value that moved under the tab.
        let before = old
            .iter()
            .find(|(changed, _)| changed == column)
            .map(|(_, value)| value.clone())
            .ok_or_else(|| {
                Error::config(format!(
                    "the edit did not carry the {column} value it replaces"
                ))
            })?;
        query.insert(
            column.clone(),
            value_to_bson(&before, raw.get(column.as_str())),
        );
        let mut set = Document::new();
        set.insert(column.clone(), value_to_bson(new, raw.get(column.as_str())));
        let mut update = Document::new();
        update.insert("$set", set);
        let mut statement = Document::new();
        statement.insert("q", query);
        statement.insert("u", update);
        statement.insert("multi", false);
        let mut command = Document::new();
        command.insert("update", write.table().to_string());
        command.insert("updates", vec![statement]);
        let reply = self.run_command_raw(command)?;
        Self::write_reply(&reply)
    }

    fn apply_insert(&mut self, write: &RowWrite, row: &[(String, Value)]) -> Result<u64> {
        let mut document = Document::new();
        for (column, value) in row {
            if column == "_id" && value.is_null() {
                continue;
            }
            if column == "_id" {
                // A new document's `_id` is an ObjectId by default; a grid cell can only carry the
                // hex spelling, so parse it back rather than storing a string where every other
                // document has an ObjectId.
                let typed = match value {
                    Value::Text(text) => ObjectId::parse_str(text.trim())
                        .map(Bson::ObjectId)
                        .unwrap_or_else(|_| value_to_bson(value, None)),
                    other => value_to_bson(other, None),
                };
                document.insert(column.clone(), typed);
                continue;
            }
            document.insert(column.clone(), value_to_bson(value, None));
        }
        let mut command = Document::new();
        command.insert("insert", write.table().to_string());
        command.insert("documents", vec![document]);
        let reply = self.run_command_raw(command)?;
        Self::write_reply(&reply)
    }

    fn apply_delete(&mut self, write: &RowWrite, pk: &[(String, Value)]) -> Result<u64> {
        let raw = self.raw_row(write, pk)?;
        let mut query = Document::new();
        query.insert("_id", raw.get("_id").cloned().unwrap_or(Bson::Null));
        let mut statement = Document::new();
        statement.insert("q", query);
        statement.insert("limit", 1);
        let mut command = Document::new();
        command.insert("delete", write.table().to_string());
        command.insert("deletes", vec![statement]);
        let reply = self.run_command_raw(command)?;
        Self::write_reply(&reply)
    }

    fn sample_documents(&mut self, collection: &str, limit: i64) -> Result<Vec<Document>> {
        let db = self.client.database(&self.database);
        let coll = db.collection::<Document>(collection);
        let mut options = FindOptions::default();
        options.limit = Some(limit);
        self.rt
            .block_on(async move {
                let mut cursor = coll.find(Document::new()).with_options(options).await?;
                let mut docs = Vec::new();
                while cursor.advance().await? {
                    docs.push(cursor.deserialize_current()?);
                }
                Ok::<Vec<Document>, mongodb::error::Error>(docs)
            })
            .map_err(|e| Error::query(describe(&e)))
    }
}

impl Driver for Mongo {
    fn kind(&self) -> DriverKind {
        DriverKind::Mongo
    }

    fn dialect(&self) -> Option<Dialect> {
        None
    }

    fn current_database(&self) -> Option<String> {
        Some(self.database.clone())
    }

    fn server_info(&mut self) -> Result<ServerInfo> {
        let reply = self.run_command_raw(doc! {"buildInfo": 1})?;
        let version = reply
            .get_str("version")
            .map(|s| s.to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        Ok(ServerInfo {
            version: format!("MongoDB {version}"),
            driver: "MongoDB".into(),
            database: Some(self.database.clone()),
            host: format!("{}:{}", self.cfg.target().0, self.cfg.target().1),
            uptime_s: None,
            size_bytes: None,
            read_only: self.cfg.read_only,
        })
    }

    fn run(&mut self, sql: &str, limit: usize) -> Result<ResultSet> {
        if sql.trim().is_empty() {
            return Err(Error::query("empty statement"));
        }
        let commands = parse_commands(sql)?;
        if commands.len() != 1 {
            return Err(Error::query(CONSOLE_FORMAT));
        }
        let mut rs = self.run_command(commands.into_iter().next().unwrap_or_default())?;
        if rs.rows.len() > limit.max(1) {
            rs.rows.truncate(limit.max(1));
            rs.truncated = true;
        }
        Ok(rs)
    }

    fn run_script(&mut self, sql: &str, limit: usize) -> Result<ResultSet> {
        if sql.trim().is_empty() {
            return Err(Error::query("empty script"));
        }
        let commands = parse_commands(sql)?;
        let mut last = ResultSet::default();
        for command in commands {
            last = self.run_command(command)?;
        }
        if last.rows.len() > limit.max(1) {
            last.rows.truncate(limit.max(1));
            last.truncated = true;
        }
        Ok(last)
    }

    fn apply_rows(&mut self, plan: &[RowWrite]) -> Result<Vec<u64>> {
        if self.cfg.read_only {
            return Err(Error::query(
                "read-only profile: only read commands are allowed",
            ));
        }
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
            .map(|write| {
                let table = write.table();
                match write {
                    RowWrite::Set { pk, changes, .. } => {
                        let query = self
                            .raw_row(write, pk)
                            .map(|raw| {
                                let mut query = Document::new();
                                query.insert(
                                    "_id",
                                    raw.get("_id").cloned().unwrap_or(Bson::Null),
                                );
                                if let Some((column, _)) = changes.first() {
                                    if let Some(old) = raw.get(column.as_str()) {
                                        query.insert(column.clone(), old.clone());
                                    }
                                }
                                ejson_doc(&query)
                            })
                            .unwrap_or_else(|_| format!("{{{}}}", write.key_label()));
                        let (column, value) = changes
                            .first()
                            .cloned()
                            .unwrap_or(("?".into(), Value::Null));
                        format!(
                            "db.getCollection({}).updateOne({query}, {{\"$set\": {{\"{column}\": {}}}}});",
                            serde_json::to_string(table).unwrap_or_default(),
                            ejson(&value_to_bson(&value, None))
                        )
                    }
                    RowWrite::Insert { row, .. } => {
                        let mut document = Document::new();
                        for (column, value) in row {
                            document.insert(column.clone(), value_to_bson(value, None));
                        }
                        format!(
                            "db.getCollection({}).insertOne({});",
                            serde_json::to_string(table).unwrap_or_default(),
                            ejson_doc(&document)
                        )
                    }
                    RowWrite::Delete { pk, .. } => {
                        let query = self
                            .raw_row(write, pk)
                            .map(|raw| {
                                let mut query = Document::new();
                                query.insert(
                                    "_id",
                                    raw.get("_id").cloned().unwrap_or(Bson::Null),
                                );
                                ejson_doc(&query)
                            })
                            .unwrap_or_else(|_| format!("{{{}}}", write.key_label()));
                        format!(
                            "db.getCollection({}).deleteOne({query});",
                            serde_json::to_string(table).unwrap_or_default()
                        )
                    }
                }
            })
            .collect()
    }

    fn dump_rows(&mut self, _schema: Option<&str>, table: &str) -> Result<String> {
        let docs = self.find_all(table, DUMP_DOCS)?;
        if docs.is_empty() {
            return Ok(format!(
                "// {} is empty\n",
                serde_json::to_string(table).unwrap_or_default()
            ));
        }
        let body = docs.iter().map(ejson_doc).collect::<Vec<_>>().join(",\n  ");
        Ok(format!(
            "// {} document(s)\ndb.getCollection({}).insertMany([\n  {body}\n]);\n",
            docs.len(),
            serde_json::to_string(table).unwrap_or_default()
        ))
    }

    fn catalog(&mut self) -> Result<Catalog> {
        let mut names = self.database_names()?;
        let current = self.database.clone();
        names.sort_by(|a, b| {
            let a_current = a == &current;
            let b_current = b == &current;
            match (a_current, b_current) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                _ => a.cmp(b),
            }
        });
        let mut schemas = Vec::new();
        for name in &names {
            if HIDDEN_DATABASES.contains(&name.as_str()) && *name != current {
                continue;
            }
            let collections = if *name == current {
                self.collection_names()?
            } else {
                let db = self.client.database(name);
                self.rt
                    .block_on(async move { db.list_collection_names().await })
                    .map_err(|e| Error::query(describe(&e)))?
            };
            let saved = self.database.clone();
            self.database = name.clone();
            let tables = (|| -> Result<Vec<Table>> {
                let mut tables = Vec::new();
                for col_name in collections {
                    let docs = self.sample_documents(&col_name, SAMPLE_LIMIT)?;
                    let cols = sample_columns(&docs);
                    let estimate = {
                        let db = self.client.database(name);
                        let coll = db.collection::<Document>(&col_name);
                        self.rt
                            .block_on(async move { coll.estimated_document_count().await })
                            .map_err(|e| Error::query(describe(&e)))?
                    };
                    let columns = cols
                        .into_iter()
                        .map(|(field, label)| {
                            let pk = field == "_id";
                            Column {
                                name: field,
                                type_name: label.to_string(),
                                nullable: true,
                                primary_key: pk,
                                ordinal: 0,
                                ..Column::default()
                            }
                        })
                        .collect();
                    let mut columns: Vec<Column> = columns;
                    for (i, col) in columns.iter_mut().enumerate() {
                        col.ordinal = (i + 1) as i64;
                    }
                    if columns.iter().all(|c| c.name != "_id") {
                        columns.insert(
                            0,
                            Column {
                                name: "_id".into(),
                                type_name: "objectId".into(),
                                nullable: true,
                                primary_key: true,
                                ordinal: 1,
                                ..Column::default()
                            },
                        );
                        for (i, col) in columns.iter_mut().enumerate() {
                            col.ordinal = (i + 1) as i64;
                        }
                    }
                    tables.push(Table {
                        schema: Some(name.clone()),
                        name: col_name,
                        kind: TableKind::Table,
                        columns,
                        row_estimate: i64::try_from(estimate).ok(),
                        ..Table::default()
                    });
                }
                Ok(tables)
            })();
            self.database = saved;
            let tables = tables?;
            schemas.push(Schema {
                name: name.clone(),
                tables,
                ..Schema::default()
            });
        }
        let driver = self
            .server_info()
            .map(|i| i.version)
            .unwrap_or_else(|_| "MongoDB".to_string());
        Ok(Catalog {
            driver,
            database: Some(current),
            databases: names,
            schemas,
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
        if filter.is_some_and(|f| !f.trim().is_empty()) {
            return Err(Error::unsupported(format!(
                "MongoDB grid filter must be a JSON query document, got '{:?}' — use the console with a find command instead",
                filter.map(|f| f.trim())
            )));
        }
        let sort = match order_by.map(str::trim).filter(|o| !o.is_empty()) {
            Some(o) => Some(parse_sort(o)?),
            None => None,
        };
        let limit = limit.max(1);
        let started = std::time::Instant::now();
        let db = self.client.database(&self.database);
        let coll = db.collection::<Document>(table);
        let mut options = FindOptions::default();
        options.skip = Some(offset as u64);
        options.limit = Some(limit as i64 + 1);
        options.sort = sort;
        let docs = self
            .rt
            .block_on(async move {
                let mut cursor = coll.find(Document::new()).with_options(options).await?;
                let mut docs = Vec::new();
                while cursor.advance().await? {
                    docs.push(cursor.deserialize_current()?);
                }
                Ok::<Vec<Document>, mongodb::error::Error>(docs)
            })
            .map_err(|e| Error::query(describe(&e)))?;
        let truncated = docs.len() > limit;
        let docs: Vec<Document> = docs.into_iter().take(limit).collect();
        self.remember(table, &docs);
        let cols = sample_columns(&docs);
        let columns: Vec<String> = cols.iter().map(|(k, _)| k.clone()).collect();
        let column_types: Vec<String> = cols.iter().map(|(_, t)| t.to_string()).collect();
        let rows = docs
            .iter()
            .map(|doc| {
                cols.iter()
                    .map(|(key, _)| doc.get(key).map(bson_to_value).unwrap_or(Value::Null))
                    .collect::<Vec<_>>()
            })
            .collect();
        Ok(ResultSet {
            columns,
            column_types,
            rows,
            affected: 0,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            truncated,
            ..ResultSet::default()
        })
    }

    fn count_rows(&mut self, _schema: Option<&str>, table: &str) -> Result<u64> {
        let db = self.client.database(&self.database);
        let coll = db.collection::<Document>(table);
        self.rt
            .block_on(async move { coll.estimated_document_count().await })
            .map_err(|e| Error::query(describe(&e)))
    }

    fn databases(&mut self) -> Result<Vec<String>> {
        self.database_names()
    }

    fn use_database(&mut self, database: &str) -> Result<()> {
        if database.trim().is_empty() {
            return Err(Error::config("empty database name"));
        }
        self.database = database.trim().to_string();
        Ok(())
    }

    fn processes(&mut self) -> Result<Vec<nook_model::DbProcess>> {
        Err(Error::unsupported(
            "MongoDB monitor processes are refused — use db.currentOp from the console instead: {\"currentOp\":1,\"localOps\":true}",
        ))
    }

    fn users(&mut self) -> Result<Vec<nook_model::DbUser>> {
        Err(Error::unsupported(
            "MongoDB user listing is refused — use usersInfo from the console instead: {\"usersInfo\":1,\"showPrivileges\":true}",
        ))
    }

    fn variables(&mut self) -> Result<Vec<(String, String)>> {
        Err(Error::unsupported(
            "MongoDB server variables are refused — use getParameter from the console instead: {\"getParameter\":\"*\"}",
        ))
    }

    fn status(&mut self) -> Result<Vec<(String, String)>> {
        let reply = self.run_command_raw(doc! {"serverStatus": 1})?;
        let mut out = Vec::new();
        for (key, value) in &reply {
            out.push((key.clone(), bson_to_value(value).as_text()));
        }
        Ok(out.into_iter().take(500).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    use bson::doc;

    #[test]
    fn a_dumped_object_id_stays_an_object_id() {
        // The grid shows an ObjectId as its hex text; a dump that wrote that text back would replay
        // as a string and the document would not be the same one. Extended JSON is the difference.
        let oid = ObjectId::parse_str("507f1f77bcf86cd799439011").expect("oid parses");
        let script = ejson(&Bson::ObjectId(oid));
        assert!(
            script.contains("\"$oid\""),
            "EJSON keeps the type: {script}"
        );
        assert!(script.contains("507f1f77bcf86cd799439011"));
        let round = bson::from_bson::<Document>(Bson::Document(doc! {
            "id": Bson::ObjectId(oid),
        }))
        .expect("document builds");
        assert!(ejson_doc(&round).contains("$oid"));
    }

    #[test]
    fn an_edited_cell_keeps_the_type_the_document_had() {
        // The grid speaks display text; writing `7` back as an Int64 where the server held an Int32
        // would change the document's shape without the user asking.
        assert_eq!(
            value_to_bson(&Value::Int(7), Some(&Bson::Int32(1))),
            Bson::Int32(7)
        );
        assert_eq!(value_to_bson(&Value::Int(7), None), Bson::Int64(7));
        assert_eq!(
            value_to_bson(&Value::Int(7), Some(&Bson::Double(1.0))),
            Bson::Double(7.0)
        );
        let date =
            Bson::DateTime(bson::DateTime::parse_rfc3339_str("2026-01-02T03:04:05Z").unwrap());
        match value_to_bson(&Value::Text("2026-01-02T03:04:05Z".into()), Some(&date)) {
            Bson::DateTime(_) => {}
            other => panic!("a date column stays a date, got {other:?}"),
        }
        // A string field keeps its text even when the text is a valid RFC3339 stamp.
        assert_eq!(
            value_to_bson(
                &Value::Text("2026-01-02T03:04:05Z".into()),
                Some(&Bson::String("ada".into()))
            ),
            Bson::String("2026-01-02T03:04:05Z".into())
        );
    }

    #[test]
    fn json_command_parses_one_document() {
        let doc = parse_commands(r#"{"find":"orders","filter":{"status":"open"},"limit":10}"#)
            .expect("one document");
        assert_eq!(doc.len(), 1);
        assert_eq!(doc[0].get_str("find").expect("find"), "orders");
        assert_eq!(doc[0].get_i64("limit").expect("limit"), 10);
        let filter = doc[0].get_document("filter").expect("filter");
        assert_eq!(filter.get_str("status").expect("status"), "open");
    }

    #[test]
    fn json_command_parses_an_array() {
        let docs = parse_commands(r#"[{"insert":"a","documents":[{"x":1}]},{"find":"a"}]"#)
            .expect("array");
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[1].get_str("find").expect("find"), "a");
    }

    #[test]
    fn non_json_input_refuses_with_the_format() {
        let err = parse_commands("not json").expect_err("not json");
        assert!(err.message().contains("JSON"), "got: {}", err.message());
        let err = parse_commands("42").expect_err("bare number");
        assert!(err.message().contains("JSON"), "got: {}", err.message());
    }

    #[test]
    fn bson_maps_to_typed_values() {
        assert_eq!(bson_to_value(&Bson::Int32(7)), Value::Int(7));
        assert_eq!(bson_to_value(&Bson::Int64(9)), Value::Int(9));
        assert_eq!(bson_to_value(&Bson::Double(1.5)), Value::Float(1.5));
        assert_eq!(bson_to_value(&Bson::Boolean(true)), Value::Bool(true));
        assert_eq!(bson_to_value(&Bson::Null), Value::Null);
        assert_eq!(
            bson_to_value(&Bson::String("x".into())),
            Value::Text("x".into())
        );
        assert_eq!(
            bson_to_value(&Bson::Binary(bson::Binary {
                subtype: bson::spec::BinarySubtype::Generic,
                bytes: vec![1, 2, 3],
            })),
            Value::Bytes(vec![1, 2, 3])
        );
        assert!(matches!(
            bson_to_value(&Bson::Decimal128("12.34".parse().expect("decimal"))),
            Value::Text(ref s) if s == "12.34"
        ));
        let oid = bson::oid::ObjectId::new();
        assert_eq!(
            bson_to_value(&Bson::ObjectId(oid)),
            Value::Text(oid.to_string())
        );
        let dt = bson::DateTime::from_system_time(std::time::SystemTime::UNIX_EPOCH);
        assert!(matches!(
            bson_to_value(&Bson::DateTime(dt)),
            Value::Timestamp(_)
        ));
    }

    #[test]
    fn nested_bson_renders_as_json_text() {
        let doc: Document = doc! {"a": 1, "b": "x"};
        let v = bson_to_value(&Bson::Document(doc));
        assert_eq!(v, Value::Json(r#"{"a":1,"b":"x"}"#.to_string()));
        let arr = bson_to_value(&Bson::Array(vec![Bson::Int32(1), Bson::Int32(2)]));
        assert_eq!(arr, Value::Json("[1,2]".to_string()));
    }

    #[test]
    fn allowlist_gates_writes_and_unknown_keys() {
        assert!(is_read_command(&doc! {"find": "orders"}));
        assert!(is_read_command(&doc! {"aggregate": "orders"}));
        assert!(is_read_command(&doc! {"dbStats": 1}));
        assert!(is_read_command(&doc! {"hello": 1}));
        assert!(!is_read_command(&doc! {"insert": "orders"}));
        assert!(!is_read_command(&doc! {"update": "orders"}));
        assert!(!is_read_command(&doc! {"delete": "orders"}));
        assert!(!is_read_command(&doc! {"find": "orders", "insert": "x"}));
        assert!(!is_read_command(&Document::new()));
    }

    #[test]
    fn sort_parses_ident_with_optional_direction() {
        let doc = parse_sort("price DESC").expect("desc sort");
        assert_eq!(doc.get_i32("price").expect("price"), -1);
        let doc = parse_sort("price").expect("bare sort");
        assert_eq!(doc.get_i32("price").expect("price"), 1);
        assert!(parse_sort("price DESC extra").is_err());
        assert!(parse_sort("price > 3").is_err());
    }

    #[test]
    fn cursor_reply_widens_documents_to_rows() {
        let reply: Document = doc! {"cursor": {"id": 0, "ns": "t.c", "firstBatch": [{"_id": 1, "n": "a"}, {"_id": 2, "n": "b"}]}, "ok": 1.0};
        let rs = reply_to_resultset(&reply, 1.0);
        assert_eq!(rs.columns, vec!["_id", "n"]);
        assert_eq!(rs.rows.len(), 2);
        assert_eq!(rs.rows[0][1], Value::Text("a".into()));
    }

    #[test]
    fn command_reply_is_one_row_of_fields() {
        let reply: Document = doc! {"ok": 1.0, "count": 3};
        let rs = reply_to_resultset(&reply, 1.0);
        assert_eq!(rs.columns, vec!["count"]);
        assert_eq!(rs.rows[0][0], Value::Int(3));
    }

    #[test]
    fn uri_db_parsing_round_trips() {
        let cfg =
            ConnectionConfig::parse("mongodb://127.0.0.1:27017/test").expect("mongodb uri parses");
        assert_eq!(cfg.kind, DriverKind::Mongo);
        assert_eq!(cfg.database, "test");
        assert_eq!(cfg.port, 27017);
        let cfg = ConnectionConfig::parse("mongodb://user:pass@host:27018/mydb").expect("creds");
        assert_eq!(cfg.user, "user");
        assert_eq!(cfg.database, "mydb");
        assert_eq!(cfg.port, 27018);
        let keys: HashSet<&str> = client_options(&cfg)
            .expect("options")
            .hosts
            .iter()
            .map(|_| "host")
            .collect();
        assert_eq!(keys.len(), 1);
    }

    #[test]
    fn catalog_schema_hides_system_databases() {
        assert!(HIDDEN_DATABASES.contains(&"admin"));
        assert!(HIDDEN_DATABASES.contains(&"local"));
        assert!(!HIDDEN_DATABASES.contains(&"test"));
    }

    #[test]
    fn base64_encodes_binary_cells() {
        assert_eq!(base64_encode(&[0u8; 3]), "AAAA");
        assert_eq!(base64_encode(b"hi"), "aGk=");
        assert_eq!(base64_encode(b"h"), "aA==");
    }
}
