//! The released `__beaver_pubsub_log__` table and its one index.
//!
//! 2.5 stores one row per published message, keyed by the wall-clock
//! `timestamp` the publisher stamped. The primary key is the only uniqueness
//! rule and the channel index is what `history`, `count` and `clear` scan, so
//! 3.0 keeps both exactly as 2.5 wrote them. `timestamp` is nullable in the
//! released shape: SQLite allows NULL in a non-integer `PRIMARY KEY`, and the
//! 2.5 DDL never added `NOT NULL`. A stricter validator would refuse a file
//! the released package wrote, so it is accepted here too.

use crate::{Error, Result};
use rusqlite::{Connection, OptionalExtension};

const TABLE: &str = "__beaver_pubsub_log__";
const CHANNEL_INDEX: &str = "idx_pubsub_channel_timestamp";

/// Create the table and its index when the caller may write, then refuse any
/// shape that is not the three columns, one-part key and one index of 2.5.
///
/// The table is validated before the index is repaired: a foreign table with
/// no index must be refused before a writable caller can build an index on top
/// of it, and a refusal leaves the schema and the rows untouched. Returns
/// whether the channel storage exists; a read-only caller meeting a file
/// without it gets `false` instead of a write.
pub(crate) fn initialize(c: &Connection, write: bool) -> Result<bool> {
    let recreated = match schema_kind(c, TABLE)?.as_deref() {
        Some("table") => {
            validate_table(c)?;
            false
        }
        None if !write => return Ok(false),
        None => {
            c.execute_batch(&format!(
                "CREATE TABLE {TABLE} (
                    timestamp REAL PRIMARY KEY,
                    channel_name TEXT NOT NULL,
                    message_payload TEXT NOT NULL
                )"
            ))?;
            validate_table(c)?;
            true
        }
        _ => return Err(incompatible("expected a table")),
    };

    match schema_kind(c, CHANNEL_INDEX)?.as_deref() {
        Some("index") => validate_index(c)?,
        None if !write => return Ok(false),
        None => {
            c.execute_batch(&format!(
                "CREATE INDEX {CHANNEL_INDEX} ON {TABLE} (channel_name, timestamp)"
            ))?;
            validate_index(c)?;
        }
        _ => return Err(incompatible("expected an index")),
    }
    initialize_order(c, write, recreated)
}

// Keep the released columns and timestamp key. A side index gives each
// successful insert a new identity, including inserts from the 2.5 wheel.
// AUTOINCREMENT prevents reuse after deleting the newest row or clearing all
// channels. Both triggers run inside the original writer's transaction.
const ORDER_TABLE: &str = "CREATE TABLE __beaver_pubsub_order__ (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    timestamp REAL NOT NULL UNIQUE
)";
const INSERT_TRIGGER: &str = "CREATE TRIGGER beaver_pubsub_order_insert
AFTER INSERT ON __beaver_pubsub_log__
WHEN typeof(NEW.timestamp) IN ('real', 'integer')
BEGIN
    INSERT INTO __beaver_pubsub_order__ (timestamp) VALUES (NEW.timestamp);
END";
const DELETE_TRIGGER: &str = "CREATE TRIGGER beaver_pubsub_order_delete
AFTER DELETE ON __beaver_pubsub_log__
BEGIN
    DELETE FROM __beaver_pubsub_order__ WHERE timestamp = OLD.timestamp;
END";

fn initialize_order(c: &Connection, write: bool, recreated: bool) -> Result<bool> {
    let order: Option<String> = c
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='__beaver_pubsub_order__' COLLATE NOCASE",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let mut statement = c.prepare(
        "SELECT sql FROM sqlite_schema WHERE type='trigger'
         AND tbl_name='__beaver_pubsub_log__' COLLATE NOCASE ORDER BY name",
    )?;
    let triggers = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    match (order.as_deref(), triggers.as_slice()) {
        (Some(ORDER_TABLE), [delete, insert])
            if delete == DELETE_TRIGGER && insert == INSERT_TRIGGER =>
        {
            Ok(true)
        }
        (None, []) if write => {
            c.execute_batch(&format!(
                "{ORDER_TABLE}; {INSERT_TRIGGER}; {DELETE_TRIGGER};"
            ))?;
            Ok(true)
        }
        (Some(ORDER_TABLE), []) if recreated => {
            // Dropping the released table also dropped its triggers, so
            // discard orphan mappings while preserving SQLite's sequence.
            c.execute_batch(&format!(
                "DELETE FROM __beaver_pubsub_order__; {INSERT_TRIGGER}; {DELETE_TRIGGER};"
            ))?;
            Ok(true)
        }
        // A legacy read-only file can still expose history. A subscription
        // requires a writer to install the sequence on the live file first.
        (None, []) => Ok(c.is_readonly("main")?),
        _ => Err(incompatible(
            "unexpected publication order table or triggers",
        )),
    }
}

/// Read the live delivery boundary. Older read-only files still support
/// history, but a writer must install the ordering triggers before a live
/// subscription can track new rows on the file.
pub(crate) fn boundary(c: &Connection) -> Result<i64> {
    if c.is_readonly("main")? && schema_kind(c, "__beaver_pubsub_order__")?.is_none() {
        return Err(Error::UnsupportedSchema(
            "live subscriptions require publication ordering; open the file writable first".into(),
        ));
    }
    Ok(
        c.prepare_cached("SELECT coalesce(max(seq), 0) FROM __beaver_pubsub_order__")?
            .query_row([], |row| row.get(0))?,
    )
}

fn schema_kind(c: &Connection, name: &str) -> Result<Option<String>> {
    Ok(c.query_row(
        "SELECT type FROM sqlite_schema WHERE name = ?1 COLLATE NOCASE",
        [name],
        |row| row.get(0),
    )
    .optional()?)
}

fn validate_table(c: &Connection) -> Result<()> {
    // `timestamp` keeps the released `notnull=0`: the 2.5 DDL declared a
    // `REAL PRIMARY KEY` without `NOT NULL`, and SQLite stores NULL for it.
    let columns_sql = format!(
        "SELECT count(*)=3 AND count(CASE
                WHEN cid=0 AND name='timestamp' AND upper(type)='REAL'
                    AND \"notnull\"=0 AND hidden=0 THEN 1
                WHEN cid=1 AND name='channel_name' AND upper(type)='TEXT'
                    AND \"notnull\"=1 AND hidden=0 THEN 1
                WHEN cid=2 AND name='message_payload' AND upper(type)='TEXT'
                    AND \"notnull\"=1 AND hidden=0 THEN 1
             END)=3
             FROM pragma_table_xinfo('{TABLE}')"
    );
    if !flag(c, &columns_sql)? {
        return Err(incompatible("unexpected columns"));
    }

    let primary_sql = format!(
        "SELECT count(*)=1 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
                AND entry.seqno=0 AND entry.name='timestamp' THEN 1 END)=1
             FROM pragma_index_list('{TABLE}') AS idx,
                  pragma_index_xinfo(idx.name) AS entry
             WHERE idx.origin='pk' AND idx.\"unique\"=1 AND entry.key=1"
    );
    if !flag(c, &primary_sql)? {
        return Err(incompatible("unexpected primary key"));
    }
    Ok(())
}

fn validate_index(c: &Connection) -> Result<()> {
    // `partial=0` refuses a WHERE-clause index even when its name and the two
    // key columns match: it would silently stop covering every row.
    let index_sql = format!(
        "SELECT count(*)=2 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
                AND ((entry.seqno=0 AND entry.name='channel_name')
                  OR (entry.seqno=1 AND entry.name='timestamp')) THEN 1 END)=2
             FROM pragma_index_list('{TABLE}') AS idx,
                  pragma_index_xinfo(idx.name) AS entry
             WHERE idx.name='{CHANNEL_INDEX}' AND idx.\"unique\"=0 AND idx.partial=0
               AND entry.key=1"
    );
    if !flag(c, &index_sql)? {
        return Err(incompatible("unexpected channel index"));
    }
    Ok(())
}

fn flag(c: &Connection, sql: &str) -> Result<bool> {
    Ok(c.query_row(sql, [], |row| row.get::<_, Option<bool>>(0))?
        .unwrap_or(false))
}

fn incompatible(reason: &str) -> Error {
    Error::UnsupportedSchema(format!("channel storage: {reason}"))
}
