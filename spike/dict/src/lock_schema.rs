//! The released `__beaver_lock_waiters__` table and its two indexes.
//!
//! 2.5 stores one row per waiting handle, keyed by the lock name and the
//! `requested_at` stamp. The primary key is the only uniqueness rule the
//! released insert depends on, and waiters are ordered by `rowid`, so 3.0
//! keeps the table shape and both `(lock_name, expires_at)` and
//! `(lock_name, waiter_id)` side indexes exactly as 2.5 wrote them.

use crate::{Error, Result};
use rusqlite::{Connection, OptionalExtension};

const TABLE: &str = "__beaver_lock_waiters__";
const EXPIRES_INDEX: &str = "idx_lock_expires";
const WAITER_INDEX: &str = "idx_lock_waiter_id";
const COLUMNS: &str = "lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL,
     requested_at REAL NOT NULL, expires_at REAL NOT NULL,
     PRIMARY KEY (lock_name, requested_at)";

/// Create the table and indexes when the caller may write, then refuse any
/// shape that is not the four columns, two-part key and two indexes of 2.5.
///
/// The table and its triggers are validated before an index is repaired: a
/// foreign table with no index must be refused before a writable caller can
/// create an index on top of it, and a refusal leaves the schema and the rows
/// untouched. Returns whether the lock storage exists; a read-only caller
/// meeting a file without it gets `false` instead of a write.
pub(crate) fn initialize(c: &Connection, write: bool) -> Result<bool> {
    match schema_kind(c, TABLE)?.as_deref() {
        Some("table") => validate_table(c)?,
        None if !write => return Ok(false),
        None => {
            c.execute_batch(&format!("CREATE TABLE {TABLE}({COLUMNS})"))?;
            validate_table(c)?;
        }
        _ => return Err(incompatible("expected a table")),
    }

    let triggers_sql = format!(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema
             WHERE type='trigger' AND tbl_name='{TABLE}' COLLATE NOCASE)"
    );
    if flag(c, &triggers_sql)? {
        return Err(incompatible("unexpected triggers"));
    }

    for (name, second) in [(EXPIRES_INDEX, "expires_at"), (WAITER_INDEX, "waiter_id")] {
        match schema_kind(c, name)?.as_deref() {
            Some("index") => validate_index(c, name, second)?,
            None if !write => return Ok(false),
            None => {
                c.execute_batch(&format!(
                    "CREATE INDEX {name} ON {TABLE} (lock_name, {second})"
                ))?;
                validate_index(c, name, second)?;
            }
            _ => return Err(incompatible("expected an index")),
        }
    }
    Ok(true)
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
    let columns_sql = format!(
        "SELECT count(*)=4 AND count(CASE
                WHEN cid=0 AND name='lock_name' AND upper(type)='TEXT'
                    AND \"notnull\"=1 AND hidden=0 THEN 1
                WHEN cid=1 AND name='waiter_id' AND upper(type)='TEXT'
                    AND \"notnull\"=1 AND hidden=0 THEN 1
                WHEN cid=2 AND name='requested_at' AND upper(type)='REAL'
                    AND \"notnull\"=1 AND hidden=0 THEN 1
                WHEN cid=3 AND name='expires_at' AND upper(type)='REAL'
                    AND \"notnull\"=1 AND hidden=0 THEN 1
             END)=4
             FROM pragma_table_xinfo('{TABLE}')"
    );
    if !flag(c, &columns_sql)? {
        return Err(incompatible("unexpected columns"));
    }

    let primary_sql = format!(
        "SELECT count(*)=2 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
                AND ((entry.seqno=0 AND entry.name='lock_name')
                  OR (entry.seqno=1 AND entry.name='requested_at')) THEN 1 END)=2
             FROM pragma_index_list('{TABLE}') AS idx,
                  pragma_index_xinfo(idx.name) AS entry
             WHERE idx.origin='pk' AND idx.\"unique\"=1 AND entry.key=1"
    );
    if !flag(c, &primary_sql)? {
        return Err(incompatible("unexpected primary key"));
    }
    Ok(())
}

fn validate_index(c: &Connection, name: &str, second: &str) -> Result<()> {
    // `partial=0` refuses a WHERE-clause index even when its name and the two
    // key columns match: it would silently stop covering every row.
    let index_sql = format!(
        "SELECT count(*)=2 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
                AND ((entry.seqno=0 AND entry.name='lock_name')
                  OR (entry.seqno=1 AND entry.name='{second}')) THEN 1 END)=2
             FROM pragma_index_list('{TABLE}') AS idx,
                  pragma_index_xinfo(idx.name) AS entry
             WHERE idx.name='{name}' AND idx.\"unique\"=0 AND idx.partial=0
               AND entry.key=1"
    );
    if !flag(c, &index_sql)? {
        return Err(incompatible("unexpected lock index"));
    }
    Ok(())
}

fn flag(c: &Connection, sql: &str) -> Result<bool> {
    Ok(c.query_row(sql, [], |row| row.get::<_, Option<bool>>(0))?
        .unwrap_or(false))
}

fn incompatible(reason: &str) -> Error {
    Error::UnsupportedSchema(format!("lock storage: {reason}"))
}
