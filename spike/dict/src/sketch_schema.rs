//! The two sketch tables and the one-time move of a 2.5 payload.
//!
//! 2.5 wrote `__beaver_sketches__` with the columns below and a bare blob. 3.0
//! keeps the columns and puts a header inside the blob, so an old row cannot be
//! read as a new one. A writable open moves those rows to
//! `__beaver_sketches_v2__` and leaves the live table empty: nothing is
//! reinterpreted and nothing is deleted.

use crate::{Error, Result, Sketch};
use rusqlite::{Connection, OptionalExtension};

const LIVE: &str = "__beaver_sketches__";
const ASIDE: &str = "__beaver_sketches_v2__";
const STATE: &str = "__beaver_sketch_state__";
/// The four bytes of a 3.0 payload's magic, as a SQLite literal.
const MAGIC: &str = "x'4256534B'";

const COLUMNS: &str = "name TEXT PRIMARY KEY, type TEXT NOT NULL,
     capacity INTEGER NOT NULL, error_rate REAL NOT NULL, data BLOB NOT NULL";

/// Create and check both tables, and move any 2.5 payload aside. Returns
/// whether they exist: a read-only caller meeting a file without them gets
/// `false` instead of a write.
pub(crate) fn initialize(c: &Connection, write: bool) -> Result<bool> {
    if !ensure_sketch(c, write, LIVE)? {
        return Ok(false);
    }
    if !ensure_state(c, write)? {
        return Ok(false);
    }
    if write {
        move_legacy(c)?;
    } else if has_legacy(c)? {
        return Ok(false);
    }
    Ok(true)
}

/// Whether the one-time move created its side table. A 3.0 file that never
/// held a 2.5 payload has no such table, and asking it for a legacy sketch is
/// an empty answer, not an error.
fn aside_exists(c: &Connection) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1 COLLATE NOCASE)",
        [ASIDE],
        |row| row.get(0),
    )?)
}

/// The sketches a 2.5 file left behind, moved aside by the upgrade: the name
/// and the payload size. Empty when there was nothing to move.
pub(crate) fn legacy(c: &Connection) -> Result<Vec<(String, i64)>> {
    if !aside_exists(c)? {
        return Ok(Vec::new());
    }
    let mut statement = c.prepare(&format!(
        "SELECT name, coalesce(length(data), 0) FROM {ASIDE} ORDER BY name"
    ))?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// One stored sketch, or `None` when the name has no row. A 2.5 payload is
/// refused here rather than read: the value has no header to trust.
pub(crate) fn load(c: &Connection, name: &str) -> Result<Option<Sketch>> {
    let blob: Option<Vec<u8>> = c
        .query_row(
            &format!("SELECT data FROM {LIVE} WHERE name = ?1"),
            [name],
            |row| row.get(0),
        )
        .optional()?;
    match blob {
        Some(bytes) => Ok(Some(Sketch::from_bytes(&bytes)?)),
        None => Ok(None),
    }
}

/// One sketch a 3.0 upgrade moved aside, read through the capacity and error
/// rate 2.5 stored beside the bare payload. Only a read-only handle asks: a
/// writable handle keeps the existing "moved aside" behavior and never writes
/// this view back into the live table.
pub(crate) fn load_legacy(c: &Connection, name: &str) -> Result<Option<Sketch>> {
    if !aside_exists(c)? {
        return Ok(None);
    }
    let row: Option<(i64, f64, Vec<u8>)> = c
        .query_row(
            &format!(
                "SELECT capacity, error_rate, data FROM {ASIDE} WHERE name = ?1 COLLATE BINARY"
            ),
            [name],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    match row {
        Some((capacity, error_rate, bytes)) => Ok(Some(Sketch::from_legacy(
            capacity.max(0) as u64,
            error_rate as f32,
            &bytes,
        )?)),
        None => Ok(None),
    }
}

fn has_legacy(c: &Connection) -> Result<bool> {
    Ok(c.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {LIVE}
             WHERE substr(data, 1, 4) IS NOT {MAGIC})"
        ),
        [],
        |row| row.get(0),
    )?)
}

fn move_legacy(c: &Connection) -> Result<Vec<String>> {
    let mut statement = c.prepare(&format!(
        "SELECT name FROM {LIVE} WHERE substr(data, 1, 4) IS NOT {MAGIC}"
    ))?;
    let names: Vec<String> = statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    drop(statement);
    if names.is_empty() {
        return Ok(names);
    }
    ensure_sketch(c, true, ASIDE)?;
    c.execute(
        &format!(
            "INSERT OR REPLACE INTO {ASIDE}(name, type, capacity, error_rate, data)
             SELECT name, type, capacity, error_rate, data FROM {LIVE}
             WHERE substr(data, 1, 4) IS NOT {MAGIC}"
        ),
        [],
    )?;
    c.execute(
        &format!("DELETE FROM {LIVE} WHERE substr(data, 1, 4) IS NOT {MAGIC}"),
        [],
    )?;
    Ok(names)
}

/// One of the two payload tables: create it if the caller may write, then
/// refuse any shape that is not the five columns of 2.5 with `name` as the key.
fn ensure_sketch(c: &Connection, write: bool, table: &str) -> Result<bool> {
    let kind: Option<String> = c
        .query_row(
            "SELECT type FROM sqlite_schema WHERE name = ?1 COLLATE NOCASE",
            [table],
            |row| row.get(0),
        )
        .optional()?;
    match kind.as_deref() {
        Some("table") => {}
        None if !write => return Ok(false),
        None => c.execute_batch(&format!("CREATE TABLE {table}({COLUMNS})"))?,
        _ => return Err(incompatible(table, "expected a table")),
    }

    let columns: bool = c.query_row(
        &format!(
            "SELECT count(*)=5 AND count(CASE
                WHEN cid=0 AND name='name' AND upper(type)='TEXT' AND pk=1 AND hidden=0 THEN 1
                WHEN cid=1 AND name='type' AND upper(type)='TEXT' AND \"notnull\"=1 AND pk=0 THEN 1
                WHEN cid=2 AND name='capacity' AND upper(type)='INTEGER' AND \"notnull\"=1 AND pk=0 THEN 1
                WHEN cid=3 AND name='error_rate' AND upper(type)='REAL' AND \"notnull\"=1 AND pk=0 THEN 1
                WHEN cid=4 AND name='data' AND upper(type)='BLOB' AND \"notnull\"=1 AND pk=0 THEN 1
             END)=5
             FROM pragma_table_xinfo('{table}')"
        ),
        [],
        |row| row.get(0),
    )?;
    if !columns {
        return Err(incompatible(table, "unexpected columns"));
    }

    let keyed: bool = c.query_row(
        &format!(
            "SELECT count(*)=1 AND sum(CASE WHEN entry.name='name' AND entry.coll='BINARY' THEN 1 ELSE 0 END)=1
             FROM pragma_index_list('{table}') AS idx, pragma_index_xinfo(idx.name) AS entry
             WHERE idx.origin='pk' AND entry.key=1"
        ),
        [],
        |row| row.get::<_, Option<bool>>(0),
    )?
    .unwrap_or(false);
    let triggers: bool = c.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger' AND tbl_name='{table}' COLLATE NOCASE)"
        ),
        [],
        |row| row.get(0),
    )?;
    if !keyed || triggers {
        return Err(incompatible(table, "unexpected key or trigger"));
    }
    Ok(true)
}

/// The state table has its own shape: a name and a revision.
fn ensure_state(c: &Connection, write: bool) -> Result<bool> {
    let kind: Option<String> = c
        .query_row(
            "SELECT type FROM sqlite_schema WHERE name = ?1 COLLATE NOCASE",
            [STATE],
            |row| row.get(0),
        )
        .optional()?;
    match kind.as_deref() {
        Some("table") => {}
        None if !write => return Ok(false),
        None => c.execute_batch(&format!(
            "CREATE TABLE {STATE}(name TEXT PRIMARY KEY, revision INTEGER NOT NULL)"
        ))?,
        _ => return Err(incompatible(STATE, "expected a table")),
    }
    let columns: bool = c.query_row(
        &format!(
            "SELECT count(*)=2 AND count(CASE
                WHEN cid=0 AND name='name' AND upper(type)='TEXT' AND pk=1 AND hidden=0 THEN 1
                WHEN cid=1 AND name='revision' AND upper(type)='INTEGER' AND \"notnull\"=1 AND pk=0 THEN 1
             END)=2 FROM pragma_table_xinfo('{STATE}')"
        ),
        [],
        |row| row.get(0),
    )?;
    if !columns {
        return Err(incompatible(STATE, "unexpected columns"));
    }
    Ok(true)
}

fn incompatible(table: &str, reason: &str) -> Error {
    Error::UnsupportedSchema(format!("sketch {table}: {reason}"))
}
