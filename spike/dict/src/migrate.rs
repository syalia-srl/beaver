//! Copy a beaver 1.x archive into a genuine 2.5 database.
//!
//! The released 2.5 migrator reads the legacy tables with a read-only
//! connection and writes a new 2.5 file. This module does the same work with
//! the native engine: the source is never written, a live WAL is read through
//! SQLite's own snapshot (`VACUUM INTO`), and the destination is published only
//! after a complete, committed 2.5 file exists in a private temporary path.
//!
//! The 2.5 shape is deliberate. Contract C8 keeps 1.x -> 2.5 -> 3.0 as the
//! supported chain: 2.5 reads the copy directly, and 3.0 opens it through its
//! ordinary 2.5-archive path. A direct 1.x -> 3.0 format is not implied.

use crate::{Error, Result};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use serde_json::Value as Json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The 1.x table names. Their presence is the positive 1.x signal: 2.x and
/// 3.0 only ever write dunder names.
pub(crate) const LEGACY_1X_TABLES: [&str; 15] = [
    "beaver_blobs",
    "beaver_collection_versions",
    "beaver_collections",
    "beaver_dicts",
    "beaver_edges",
    "beaver_fts_index",
    "beaver_lists",
    "beaver_lock_waiters",
    "beaver_logs",
    "beaver_manager_versions",
    "beaver_priority_queues",
    "beaver_pubsub_log",
    "beaver_sketches",
    "beaver_trigrams",
    "beaver_vector_change_log",
];

/// 1.x tables whose columns are copied straight into the 2.5 table.
pub(crate) const STRAIGHT_COPY: [(&str, &str, &[&str]); 5] = [
    (
        "beaver_blobs",
        "__beaver_blobs__",
        &["store_name", "key", "data", "metadata"],
    ),
    (
        "beaver_logs",
        "__beaver_logs__",
        &["log_name", "timestamp", "data"],
    ),
    (
        "beaver_priority_queues",
        "__beaver_priority_queues__",
        &["queue_name", "priority", "timestamp", "data"],
    ),
    (
        "beaver_sketches",
        "__beaver_sketches__",
        &["name", "type", "capacity", "error_rate", "data"],
    ),
    (
        "beaver_edges",
        "__beaver_edges__",
        &[
            "collection",
            "source_item_id",
            "target_item_id",
            "label",
            "metadata",
        ],
    ),
];

/// Derived 1.x indices, regenerated from the migrated data instead of copied.
pub(crate) const REBUILT: [(&str, &str); 2] = [
    (
        "beaver_fts_index",
        "derived full-text index; regenerated from migrated documents",
    ),
    (
        "beaver_trigrams",
        "derived fuzzy index, incompatible 1.x schema; regenerated",
    ),
];

/// Tables with no meaningful 2.5 counterpart.
pub(crate) const DROPPED: [(&str, &str); 5] = [
    (
        "beaver_collection_versions",
        "cache-invalidation bookkeeping, meaningless across the version boundary",
    ),
    (
        "beaver_manager_versions",
        "cache-invalidation bookkeeping, 2.5 starts fresh at 0",
    ),
    (
        "beaver_vector_change_log",
        "1.x incremental-index bookkeeping with no 2.5 equivalent",
    ),
    (
        "beaver_lock_waiters",
        "ephemeral runtime state from a process that is no longer running",
    ),
    (
        "beaver_pubsub_log",
        "ephemeral undelivered pub/sub messages from a dead 1.x process",
    ),
];

const MODERN_STORES: [(&str, &str, &str); 4] = [
    ("dicts", "__beaver_dicts__", "dict_name"),
    ("lists", "__beaver_lists__", "list_name"),
    ("documents", "__beaver_documents__", "collection"),
    ("vectors", "__beaver_vectors__", "collection"),
];

const BATCH: usize = 500;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// What a migration did, or what a dry run would do.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MigrationReport {
    pub source: String,
    pub destination: Option<String>,
    pub legacy_version: String,
    pub dry_run: bool,
    pub wal_bytes: Option<u64>,
    pub dicts: BTreeMap<String, u64>,
    pub lists: BTreeMap<String, u64>,
    pub documents: BTreeMap<String, u64>,
    pub vectors: BTreeMap<String, u64>,
    pub copied: BTreeMap<String, u64>,
    pub rebuilt: BTreeMap<String, String>,
    pub dropped: BTreeMap<String, String>,
    pub split_brain: bool,
    pub modern: BTreeMap<String, BTreeMap<String, u64>>,
}

impl MigrationReport {
    pub fn total_rows(&self) -> u64 {
        self.dicts.values().sum::<u64>()
            + self.lists.values().sum::<u64>()
            + self.documents.values().sum::<u64>()
            + self.vectors.values().sum::<u64>()
            + self.copied.values().sum::<u64>()
    }
}

/// Inspect a 1.x archive read-only and report what a migration would do.
/// The source is snapshotted, so the report describes one coherent view even
/// while a writer is appending to its WAL.
pub fn plan_migration(source: impl AsRef<Path>) -> Result<MigrationReport> {
    let source = source.as_ref();
    let connection = open_source(source)?;
    let snapshot = tempfile::tempdir()?;
    let snapshot_path = snapshot.path().join("snapshot.db");
    snapshot_into(&connection, &snapshot_path)?;
    drop(connection);
    let copy = open_snapshot(&snapshot_path)?;
    inspect(&copy, source, None, true)
}

/// Write a 2.5 copy of the 1.x archive at `source` to `destination`.
///
/// `destination` must not exist. The source is read through a private snapshot
/// and never written. The output is committed in a private temporary file and
/// published with a no-clobber operation, so a failure leaves no destination.
pub fn migrate_database(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
) -> Result<MigrationReport> {
    let source = source.as_ref();
    let destination = destination.as_ref();
    if destination.exists() {
        return Err(Error::DestinationExists(display(destination)));
    }

    let connection = open_source(source)?;
    let snapshot = tempfile::tempdir()?;
    let snapshot_path = snapshot.path().join("snapshot.db");
    snapshot_into(&connection, &snapshot_path)?;
    drop(connection);
    let copy = open_snapshot(&snapshot_path)?;
    let report = inspect(&copy, source, Some(destination), false)?;
    if report.split_brain {
        let names = table_names(&copy)?;
        return Err(split_brain_error(source, &legacy_tables(&names), &report));
    }

    let directory = destination.parent().unwrap_or_else(|| Path::new("."));
    let staging = tempfile::Builder::new()
        .prefix(".beaver-migrate-")
        .suffix(".db")
        .tempfile_in(directory)?;
    copy_into(&copy, staging.path(), report.clone())?;
    drop(copy);

    staging
        .persist_noclobber(destination)
        .map_err(|error| match error.error.kind() {
            std::io::ErrorKind::AlreadyExists => Error::DestinationExists(display(destination)),
            _ => Error::Io(error.error),
        })?;
    Ok(report)
}

/// Open the source without writing it. A locked read sees a committed WAL; a
/// sealed read (`immutable=1`) is selected only when no WAL frame can be lost.
fn open_source(source: &Path) -> Result<Connection> {
    let text = source
        .to_str()
        .ok_or_else(|| Error::Invalid("source path is not valid UTF-8".into()))?;
    let file = crate::readable_file(text)?;
    let wal = wal_bytes(source);
    if sealed_media(source) {
        return match wal {
            Some(bytes) if bytes > 0 => Err(Error::ReadOnlyUnavailable(format!(
                "the source is on read-only media and has a -wal sidecar of {bytes} \
                 bytes, and a sealed open would omit committed frames. Checkpoint it \
                 with a writable open, move the source to a writable directory, or \
                 copy a consistent snapshot with SQLite's backup API or VACUUM INTO"
            ))),
            _ => crate::open_sealed(&file, BUSY_TIMEOUT),
        };
    }
    match crate::open_locked(&file, BUSY_TIMEOUT) {
        Ok(connection) => Ok(connection),
        Err(Error::ReadOnlyUnavailable(detail)) => match wal {
            Some(bytes) if bytes > 0 => Err(Error::ReadOnlyUnavailable(format!(
                "{detail}; the source has a -wal sidecar of {bytes} bytes, and a \
                 sealed open would omit committed frames. Checkpoint it with a \
                 writable open, move the source to a writable directory, or copy \
                 a consistent snapshot with SQLite's backup API or VACUUM INTO"
            ))),
            _ => crate::open_sealed(&file, BUSY_TIMEOUT),
        },
        Err(error) => Err(error),
    }
}

/// The directory holding the source has no write bit for anyone. This is the
/// condition that makes SQLite's `mode=ro` snapshot fail even though the open
/// itself succeeds; `immutable=1` is safe only when no WAL frame is pending.
fn sealed_media(source: &Path) -> bool {
    let directory = source.parent().unwrap_or_else(|| Path::new("."));
    std::fs::metadata(directory)
        .map(|metadata| metadata.permissions().readonly())
        .unwrap_or(false)
}

fn open_snapshot(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    Ok(connection)
}

/// Materialize one coherent view of the source, WAL included, with SQLite's
/// own copy semantics. The source connection's busy timeout governs a live
/// writer; the source is only read.
pub(crate) fn snapshot_into(source: &Connection, path: &Path) -> Result<()> {
    let path = path
        .to_str()
        .ok_or_else(|| Error::Invalid("snapshot path is not valid UTF-8".into()))?;
    source.execute("VACUUM INTO ?1", [path])?;
    Ok(())
}

fn inspect(
    copy: &Connection,
    source: &Path,
    destination: Option<&Path>,
    dry_run: bool,
) -> Result<MigrationReport> {
    let names = table_names(copy)?;
    let legacy = legacy_tables(&names);
    if legacy.is_empty() {
        return Err(Error::LegacySchema(format!(
            "Database {} has no beaver 1.x tables; there is nothing to migrate. \
             If it is already a 2.x database, open it directly.",
            display(source)
        )));
    }
    let modern = modern_tables(&names);
    let mut report = MigrationReport {
        source: display(source),
        destination: destination.map(display),
        legacy_version: legacy_version(copy, &names)?,
        dry_run,
        wal_bytes: wal_bytes(source),
        dicts: BTreeMap::new(),
        lists: BTreeMap::new(),
        documents: BTreeMap::new(),
        vectors: BTreeMap::new(),
        copied: BTreeMap::new(),
        rebuilt: BTreeMap::new(),
        dropped: BTreeMap::new(),
        split_brain: !modern.is_empty(),
        modern: BTreeMap::new(),
    };
    validate_legacy_shape(copy, &names)?;
    if !modern.is_empty() {
        report.modern = modern_side(copy, &modern)?;
    }

    if names.contains("beaver_dicts") {
        for (name, count) in grouped_counts(copy, "beaver_dicts", "dict_name", true)? {
            report.dicts.insert(name, count);
        }
    }
    if names.contains("beaver_lists") {
        for (name, count) in grouped_counts(copy, "beaver_lists", "list_name", false)? {
            report.lists.insert(name, count);
        }
    }
    if names.contains("beaver_collections") {
        for (name, docs, vectors) in collection_counts(copy)? {
            if docs > 0 {
                report.documents.insert(name.clone(), docs);
            }
            if vectors > 0 {
                report.vectors.insert(name, vectors);
            }
        }
    }
    for (legacy_table, _, _) in STRAIGHT_COPY {
        if names.contains(legacy_table) {
            let count = count(copy, legacy_table)?;
            if count > 0 {
                report.copied.insert(legacy_table.to_string(), count);
            }
        }
    }
    for (table, why) in REBUILT {
        if names.contains(table) {
            report.rebuilt.insert(table.to_string(), why.to_string());
        }
    }
    for (table, why) in DROPPED {
        if names.contains(table) {
            let count = count(copy, table)?;
            report
                .dropped
                .insert(table.to_string(), format!("{why} ({count} rows)"));
        }
    }
    Ok(report)
}

fn split_brain_error(
    source: &Path,
    legacy: &[String],
    report: &MigrationReport,
) -> Error {
    let modern: Vec<String> = report.modern.keys().cloned().collect();
    Error::LegacySchema(format!(
        "Database {} is SPLIT-BRAIN: it holds both a beaver 1.x dataset and a \
         beaver 2.x dataset side by side.\n  legacy tables: {}\n  2.x stores: {}\n\
         Automatic migration is refused. The two datasets are disjoint and \
         reconciling them means deciding which writes win — an \
         application-level judgement this tool must not make silently. Run \
         `plan_migration` to see row counts on both sides, then dump and merge \
         them deliberately. See docs/migration-1x-to-2x.md.",
        display(source),
        legacy.join(", "),
        modern.join(", ")
    ))
}

pub(crate) fn table_names(connection: &Connection) -> Result<BTreeSet<String>> {
    let mut statement =
        connection.prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")?;
    let names = statement.query_map([], |row| row.get::<_, String>(0))?;
    Ok(names.collect::<rusqlite::Result<BTreeSet<_>>>()?)
}

pub(crate) fn legacy_tables(names: &BTreeSet<String>) -> Vec<String> {
    names
        .iter()
        .filter(|name| LEGACY_1X_TABLES.contains(&name.as_str()))
        .cloned()
        .collect()
}

pub(crate) fn modern_tables(names: &BTreeSet<String>) -> Vec<String> {
    names
        .iter()
        .filter(|name| name.starts_with("__beaver_") && name.ends_with("__"))
        .cloned()
        .collect()
}

fn count(connection: &Connection, table: &str) -> Result<u64> {
    let sql = format!("SELECT COUNT(*) FROM \"{table}\"");
    let value: i64 = connection.query_row(&sql, [], |row| row.get(0))?;
    Ok(value.max(0) as u64)
}

fn grouped_counts(
    connection: &Connection,
    table: &str,
    column: &str,
    skip_metadata: bool,
) -> Result<Vec<(String, u64)>> {
    let filter = if skip_metadata {
        " WHERE dict_name != '__metadata__'"
    } else {
        ""
    };
    let sql = format!(
        "SELECT \"{column}\", COUNT(*) FROM \"{table}\"{filter} \
         GROUP BY \"{column}\" ORDER BY \"{column}\""
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?.max(0) as u64))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn collection_counts(connection: &Connection) -> Result<Vec<(String, u64, u64)>> {
    let mut statement = connection.prepare(
        "SELECT collection, COUNT(metadata), COUNT(item_vector) \
         FROM beaver_collections GROUP BY collection ORDER BY collection",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?.max(0) as u64,
            row.get::<_, i64>(2)?.max(0) as u64,
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(crate) fn legacy_version(
    connection: &Connection,
    names: &BTreeSet<String>,
) -> Result<String> {
    if !names.contains("beaver_dicts") {
        return Ok("unknown".into());
    }
    let value: Option<String> = connection
        .query_row(
            "SELECT value FROM beaver_dicts \
             WHERE dict_name = '__metadata__' AND key = 'version'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(value) = value else {
        return Ok("unknown".into());
    };
    Ok(serde_json::from_str::<String>(&value).unwrap_or(value))
}

fn modern_side(
    connection: &Connection,
    modern: &[String],
) -> Result<BTreeMap<String, BTreeMap<String, u64>>> {
    let mut side: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    for (kind, table, column) in MODERN_STORES {
        if !modern.iter().any(|name| name == table) {
            continue;
        }
        let sql = format!(
            "SELECT \"{column}\", COUNT(*) FROM \"{table}\" \
             GROUP BY \"{column}\" ORDER BY \"{column}\""
        );
        let mut statement = match connection.prepare(&sql) {
            Ok(statement) => statement,
            Err(_) => continue,
        };
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?.max(0) as u64))
        });
        let Ok(rows) = rows else { continue };
        let mut stores = BTreeMap::new();
        for row in rows {
            let Ok((name, count)) = row else { continue };
            stores.insert(name, count);
        }
        if !stores.is_empty() {
            side.insert(kind.to_string(), stores);
        }
    }
    let accounted: BTreeSet<&str> = MODERN_STORES.iter().map(|(_, table, _)| *table).collect();
    let mut other = BTreeMap::new();
    for table in modern {
        if accounted.contains(table.as_str()) {
            continue;
        }
        let count = count(connection, table)?;
        if count > 0 {
            other.insert(table.clone(), count);
        }
    }
    if !other.is_empty() {
        side.insert("other tables".into(), other);
    }
    Ok(side)
}

/// Create the 2.5 schema in `path` and copy every supported row. The database
/// is written in one transaction; any error rolls it back and the private
/// staging file is discarded by its owner.
pub(crate) fn copy_into(
    source: &Connection,
    path: &Path,
    report: MigrationReport,
) -> Result<()> {
    let mut output = Connection::open(path)?;
    output.busy_timeout(BUSY_TIMEOUT)?;
    output.execute_batch(
        "PRAGMA journal_mode = MEMORY;
         PRAGMA synchronous = OFF;
         PRAGMA temp_store = MEMORY;",
    )?;
    create_25_schema(&output)?;
    {
        let transaction = output.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if table_exists(source, "beaver_dicts")? {
            copy_dicts(source, &transaction)?;
        }
        if table_exists(source, "beaver_lists")? {
            copy_lists(source, &transaction)?;
        }
        copy_straight(source, &transaction, &report)?;
        if table_exists(source, "beaver_collections")? {
            copy_collections(source, &transaction)?;
        }
        transaction.pragma_update(None, "user_version", 1)?;
        transaction.commit()?;
    }
    Ok(())
}

pub(crate) fn create_25_schema(connection: &Connection) -> Result<()> {
    Ok(connection.execute_batch(SCHEMA_25)?)
}

const SCHEMA_25: &str = r#"
CREATE TABLE __beaver_blobs__ (
    store_name TEXT NOT NULL,
    key TEXT NOT NULL,
    data BLOB NOT NULL,
    metadata TEXT,
    PRIMARY KEY (store_name, key)
);
CREATE TABLE __beaver_manager_versions__ (
    namespace TEXT PRIMARY KEY,
    version INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE __beaver_dicts__ (
    dict_name TEXT NOT NULL,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    expires_at REAL,
    PRIMARY KEY (dict_name, key)
);
CREATE TABLE __beaver_lists__ (
    list_name TEXT NOT NULL,
    item_order TEXT NOT NULL,
    item_value TEXT NOT NULL,
    PRIMARY KEY (list_name, item_order)
);
CREATE TABLE __beaver_lock_waiters__ (
    lock_name TEXT NOT NULL,
    waiter_id TEXT NOT NULL,
    requested_at REAL NOT NULL,
    expires_at REAL NOT NULL,
    PRIMARY KEY (lock_name, requested_at)
);
CREATE INDEX idx_lock_expires ON __beaver_lock_waiters__ (lock_name, expires_at);
CREATE INDEX idx_lock_waiter_id ON __beaver_lock_waiters__ (lock_name, waiter_id);
CREATE TABLE __beaver_logs__ (
    log_name TEXT NOT NULL,
    timestamp REAL NOT NULL,
    data TEXT NOT NULL,
    PRIMARY KEY (log_name, timestamp)
);
CREATE INDEX idx_logs_timestamp ON __beaver_logs__ (log_name, timestamp);
CREATE TABLE __beaver_field_index__ (
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    item_key TEXT NOT NULL,
    field TEXT NOT NULL,
    value TEXT,
    value_num REAL,
    PRIMARY KEY (kind, name, item_key, field)
);
CREATE INDEX idx_field_lookup ON __beaver_field_index__ (kind, name, field, value);
CREATE INDEX idx_field_lookup_num ON __beaver_field_index__ (kind, name, field, value_num);
CREATE TABLE __beaver_field_index_manifest__ (
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    field TEXT NOT NULL,
    complete INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (kind, name, field)
);
CREATE TABLE __beaver_priority_queues__ (
    queue_name TEXT NOT NULL,
    priority REAL NOT NULL,
    timestamp REAL NOT NULL,
    data TEXT NOT NULL
);
CREATE INDEX idx_priority_queue_order ON __beaver_priority_queues__ (queue_name, priority ASC, timestamp ASC);
CREATE TABLE __beaver_pubsub_log__ (
    timestamp REAL PRIMARY KEY,
    channel_name TEXT NOT NULL,
    message_payload TEXT NOT NULL
);
CREATE INDEX idx_pubsub_channel_timestamp ON __beaver_pubsub_log__ (channel_name, timestamp);
CREATE TABLE __beaver_sketches__ (
    name TEXT PRIMARY KEY,
    type TEXT NOT NULL,
    capacity INTEGER NOT NULL,
    error_rate REAL NOT NULL,
    data BLOB NOT NULL
);
CREATE TABLE __beaver_documents__ (
    collection TEXT NOT NULL,
    item_id TEXT NOT NULL,
    data TEXT NOT NULL,
    PRIMARY KEY (collection, item_id)
);
CREATE VIRTUAL TABLE __beaver_fts_index__ USING fts5(
    collection,
    item_id,
    field_path,
    field_content,
    tokenize = 'porter'
);
CREATE TABLE __beaver_trigrams__ (
    collection TEXT NOT NULL,
    item_id TEXT NOT NULL,
    trigram TEXT NOT NULL,
    PRIMARY KEY (collection, item_id, trigram)
);
CREATE INDEX idx_trigram_lookup ON __beaver_trigrams__ (collection, trigram);
CREATE TABLE __beaver_edges__ (
    collection TEXT NOT NULL,
    source_item_id TEXT NOT NULL,
    target_item_id TEXT NOT NULL,
    label TEXT NOT NULL,
    metadata TEXT,
    PRIMARY KEY (collection, source_item_id, target_item_id, label)
);
CREATE INDEX idx_edges_target ON __beaver_edges__ (collection, target_item_id);
CREATE TABLE __beaver_vectors__ (
    collection TEXT NOT NULL,
    item_id TEXT NOT NULL,
    vector BLOB NOT NULL,
    metadata TEXT,
    PRIMARY KEY (collection, item_id)
);
CREATE TABLE __beaver_lsh_config__ (
    collection TEXT PRIMARY KEY,
    hyperplanes BLOB NOT NULL
);
CREATE TABLE __beaver_lsh_index__ (
    collection TEXT NOT NULL,
    bucket_id INTEGER NOT NULL,
    item_id TEXT NOT NULL,
    PRIMARY KEY (collection, bucket_id, item_id)
);
CREATE INDEX idx_lsh_lookup ON __beaver_lsh_index__ (collection, bucket_id);
"#;

fn copy_dicts(source: &Connection, output: &rusqlite::Transaction<'_>) -> Result<()> {
    let mut read = source.prepare(
        "SELECT dict_name, key, value, expires_at FROM beaver_dicts \
         WHERE dict_name != '__metadata__'",
    )?;
    let mut rows = read.query([])?;
    loop {
        let mut batch = Vec::with_capacity(BATCH);
        while batch.len() < BATCH {
            let Some(row) = rows.next()? else { break };
            batch.push((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<f64>>(3)?,
            ));
        }
        if batch.is_empty() {
            break;
        }
        let mut insert = output.prepare(
            "INSERT INTO __beaver_dicts__ (dict_name, key, value, expires_at) \
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for row in batch {
            insert.execute(rusqlite::params![row.0, row.1, row.2, row.3])?;
        }
    }
    Ok(())
}

fn copy_lists(source: &Connection, output: &rusqlite::Transaction<'_>) -> Result<()> {
    let names: Vec<String> = {
        let mut statement = source.prepare(
            "SELECT DISTINCT list_name FROM beaver_lists ORDER BY list_name",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for name in names {
        let values: Vec<String> = {
            let mut statement = source
                .prepare("SELECT item_value FROM beaver_lists WHERE list_name = ?1 ORDER BY item_order")?;
            let rows = statement.query_map([name.as_str()], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut insert = output.prepare(
            "INSERT INTO __beaver_lists__ (list_name, item_order, item_value) \
             VALUES (?1, ?2, ?3)",
        )?;
        let mut previous: Option<String> = None;
        for value in values {
            let key = crate::fracdex::between(previous.as_deref(), None)?;
            insert.execute(rusqlite::params![name, key, value])?;
            previous = Some(key);
        }
    }
    Ok(())
}

fn copy_straight(
    source: &Connection,
    output: &rusqlite::Transaction<'_>,
    report: &MigrationReport,
) -> Result<()> {
    for (legacy, modern, columns) in STRAIGHT_COPY {
        if !report.copied.contains_key(legacy) {
            continue;
        }
        let column_list = columns.join(", ");
        let placeholders = (1..=columns.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let select = format!("SELECT {column_list} FROM {legacy}");
        let insert = format!(
            "INSERT INTO {modern} ({column_list}) VALUES ({placeholders})"
        );
        let mut read = source.prepare(&select)?;
        let mut rows = read.query([])?;
        let mut write = output.prepare(&insert)?;
        loop {
            let mut batch = Vec::with_capacity(BATCH);
            while batch.len() < BATCH {
                let Some(row) = rows.next()? else { break };
                let mut values = Vec::with_capacity(columns.len());
                for index in 0..columns.len() {
                    values.push(row.get::<_, Value>(index)?);
                }
                batch.push(values);
            }
            if batch.is_empty() {
                break;
            }
            for values in batch {
                write.execute(rusqlite::params_from_iter(values))?;
            }
        }
    }
    Ok(())
}

fn copy_collections(
    source: &Connection,
    output: &rusqlite::Transaction<'_>,
) -> Result<()> {
    let fuzzy = fuzzy_collections(source)?;
    let mut read = source.prepare(
        "SELECT collection, item_id, metadata, item_vector FROM beaver_collections",
    )?;
    let mut rows = read.query([])?;
    loop {
        let mut batch = Vec::with_capacity(BATCH);
        while batch.len() < BATCH {
            let Some(row) = rows.next()? else { break };
            batch.push((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<Vec<u8>>>(3)?,
            ));
        }
        if batch.is_empty() {
            break;
        }
        let mut docs = Vec::new();
        let mut fts = Vec::new();
        let mut trigrams = BTreeSet::new();
        let mut vectors = Vec::new();
        for (collection, item_id, metadata, vector) in batch {
            if let Some(text) = metadata.as_ref() {
                docs.push((collection.clone(), item_id.clone(), text.clone()));
                if let Ok(body) = serde_json::from_str::<Json>(text) {
                    let mut flat = Vec::new();
                    flatten(&body, "", &mut flat);
                    for (path, content) in
                        flat.iter().filter(|(_, value)| !value.trim().is_empty())
                    {
                        fts.push((
                            collection.clone(),
                            item_id.clone(),
                            path.clone(),
                            content.clone(),
                        ));
                    }
                    if fuzzy.contains(&collection) {
                        let full = flat
                            .iter()
                            .filter(|(_, value)| !value.trim().is_empty())
                            .map(|(_, content)| content.as_str())
                            .collect::<Vec<_>>()
                            .join(" ")
                            .to_lowercase();
                        for trigram in trigrams_of(&full) {
                            trigrams.insert((
                                collection.clone(),
                                item_id.clone(),
                                trigram,
                            ));
                        }
                    }
                }
            }
            if let Some(vector) = vector {
                vectors.push((collection, item_id, vector, metadata));
            }
        }
        if !docs.is_empty() {
            let mut insert = output.prepare(
                "INSERT OR REPLACE INTO __beaver_documents__ (collection, item_id, data) \
                 VALUES (?1, ?2, ?3)",
            )?;
            for row in docs {
                insert.execute(rusqlite::params![row.0, row.1, row.2])?;
            }
        }
        if !fts.is_empty() {
            let mut insert = output.prepare(
                "INSERT INTO __beaver_fts_index__ (collection, item_id, field_path, field_content) \
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for row in fts {
                insert.execute(rusqlite::params![row.0, row.1, row.2, row.3])?;
            }
        }
        if !trigrams.is_empty() {
            let mut insert = output.prepare(
                "INSERT OR IGNORE INTO __beaver_trigrams__ (collection, item_id, trigram) \
                 VALUES (?1, ?2, ?3)",
            )?;
            for row in trigrams {
                insert.execute(rusqlite::params![row.0, row.1, row.2])?;
            }
        }
        if !vectors.is_empty() {
            let mut insert = output.prepare(
                "INSERT OR REPLACE INTO __beaver_vectors__ \
                 (collection, item_id, vector, metadata) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for row in vectors {
                insert.execute(rusqlite::params![row.0, row.1, row.2, row.3])?;
            }
        }
    }
    Ok(())
}

fn fuzzy_collections(source: &Connection) -> Result<BTreeSet<String>> {
    let exists: bool = source.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='beaver_trigrams')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(BTreeSet::new());
    }
    let mut statement = source.prepare("SELECT DISTINCT collection FROM beaver_trigrams")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<BTreeSet<_>>>()?)
}

pub(crate) fn table_exists(connection: &Connection, table: &str) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )?)
}

fn validate_legacy_shape(connection: &Connection, names: &BTreeSet<String>) -> Result<()> {
    for (table, columns) in [
        (
            "beaver_dicts",
            &["dict_name", "key", "value", "expires_at"][..],
        ),
        ("beaver_lists", &["list_name", "item_order", "item_value"][..]),
        (
            "beaver_collections",
            &["collection", "item_id", "item_vector", "metadata"][..],
        ),
    ] {
        if names.contains(table) {
            validate_columns(connection, table, columns)?;
        }
    }
    for (legacy, _, columns) in STRAIGHT_COPY {
        if names.contains(legacy) {
            validate_columns(connection, legacy, columns)?;
        }
    }
    Ok(())
}

fn validate_columns(connection: &Connection, table: &str, expected: &[&str]) -> Result<()> {
    let sql = format!("PRAGMA table_xinfo(\"{table}\")");
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
    let actual = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    if actual.len() != expected.len()
        || actual
            .iter()
            .zip(expected)
            .any(|(actual, expected)| actual.as_str() != *expected)
    {
        return Err(Error::UnsupportedSchema(format!(
            "1.x table {table} has columns {actual:?}; expected {expected:?}"
        )));
    }
    Ok(())
}

/// The 1.x flattening rule: object keys join with a dot, arrays keep their
/// parent path, and only string leaves are indexed.
pub(crate) fn flatten(value: &Json, parent: &str, out: &mut Vec<(String, String)>) {
    match value {
        Json::Object(map) => {
            for (key, child) in map {
                let path = if parent.is_empty() {
                    key.clone()
                } else {
                    format!("{parent}.{key}")
                };
                flatten(child, &path, out);
            }
        }
        Json::Array(items) => {
            for item in items {
                match item {
                    Json::Object(_) | Json::Array(_) => flatten(item, parent, out),
                    Json::String(text) => out.push((parent.to_string(), text.clone())),
                    _ => {}
                }
            }
        }
        Json::String(text) => out.push((parent.to_string(), text.clone())),
        _ => {}
    }
}

/// The 1.x trigram rule: lower-case the joined field text and take every
/// three-code-point window.
pub(crate) fn trigrams_of(text: &str) -> BTreeSet<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = BTreeSet::new();
    if chars.len() < 3 {
        return out;
    }
    for index in 0..=chars.len() - 3 {
        out.insert(chars[index..index + 3].iter().copied().collect());
    }
    out
}

pub(crate) fn wal_bytes(source: &Path) -> Option<u64> {
    let mut path = source.as_os_str().to_os_string();
    path.push("-wal");
    std::fs::metadata(PathBuf::from(path))
        .ok()
        .map(|metadata| metadata.len())
}

fn display(path: &Path) -> String {
    path.display().to_string()
}
