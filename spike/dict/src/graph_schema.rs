//! The released `__beaver_edges__` table and its reverse index.
//!
//! 2.5 stores one row per directed edge, keyed by the collection, the source,
//! the target and the label. The primary key is the only ordering the released
//! traversal queries see, so 3.0 keeps both the table shape and the
//! `(collection, target_item_id)` side index exactly as 2.5 wrote them.

use crate::{Error, Result};
use rusqlite::{Connection, OptionalExtension};

const TABLE: &str = "__beaver_edges__";
const INDEX: &str = "idx_edges_target";
const COLUMNS: &str = "collection TEXT NOT NULL, source_item_id TEXT NOT NULL,
     target_item_id TEXT NOT NULL, label TEXT NOT NULL, metadata TEXT,
     PRIMARY KEY (collection, source_item_id, target_item_id, label)";

/// Create the table and index when the caller may write, then refuse any shape
/// that is not the five columns, four-part key and reverse index of 2.5.
/// Returns whether the graph storage exists; a read-only caller meeting a file
/// without it gets `false` instead of a write.
pub(crate) fn initialize(c: &Connection, write: bool) -> Result<bool> {
    let kind: Option<String> = c
        .query_row(
            "SELECT type FROM sqlite_schema WHERE name = ?1 COLLATE NOCASE",
            [TABLE],
            |row| row.get(0),
        )
        .optional()?;
    match kind.as_deref() {
        Some("table") => {}
        None if !write => return Ok(false),
        None => c.execute_batch(&format!("CREATE TABLE {TABLE}({COLUMNS})"))?,
        _ => return Err(incompatible("expected a table")),
    }
    if !ensure_index(c, write)? {
        return Ok(false);
    }
    Ok(true)
}

fn ensure_index(c: &Connection, write: bool) -> Result<bool> {
    let kind: Option<String> = c
        .query_row(
            "SELECT type FROM sqlite_schema WHERE name = ?1 COLLATE NOCASE",
            [INDEX],
            |row| row.get(0),
        )
        .optional()?;
    match kind.as_deref() {
        Some("index") => {}
        None if !write => return Ok(false),
        None => c.execute_batch(&format!(
            "CREATE INDEX {INDEX} ON {TABLE} (collection, target_item_id)"
        ))?,
        _ => return Err(incompatible("expected an index")),
    }

    let columns_sql = format!(
        "SELECT count(*)=5 AND count(CASE
                WHEN cid=0 AND name='collection' AND upper(type)='TEXT'
                    AND \"notnull\"=1 AND pk=1 AND hidden=0 THEN 1
                WHEN cid=1 AND name='source_item_id' AND upper(type)='TEXT'
                    AND \"notnull\"=1 AND pk=2 AND hidden=0 THEN 1
                WHEN cid=2 AND name='target_item_id' AND upper(type)='TEXT'
                    AND \"notnull\"=1 AND pk=3 AND hidden=0 THEN 1
                WHEN cid=3 AND name='label' AND upper(type)='TEXT'
                    AND \"notnull\"=1 AND pk=4 AND hidden=0 THEN 1
                WHEN cid=4 AND name='metadata' AND upper(type)='TEXT'
                    AND \"notnull\"=0 AND pk=0 AND hidden=0 THEN 1
             END)=5
             FROM pragma_table_xinfo('{TABLE}')"
    );
    let columns = flag(c, &columns_sql)?;
    if !columns {
        return Err(incompatible("unexpected columns"));
    }

    let primary_sql = format!(
        "SELECT count(*)=4 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
                AND ((entry.seqno=0 AND entry.name='collection')
                  OR (entry.seqno=1 AND entry.name='source_item_id')
                  OR (entry.seqno=2 AND entry.name='target_item_id')
                  OR (entry.seqno=3 AND entry.name='label')) THEN 1 END)=4
             FROM pragma_index_list('{TABLE}') AS idx,
                  pragma_index_xinfo(idx.name) AS entry
             WHERE idx.origin='pk' AND idx.\"unique\"=1 AND entry.key=1"
    );
    let primary = flag(c, &primary_sql)?;
    if !primary {
        return Err(incompatible("unexpected primary key"));
    }

    let reverse_sql = format!(
        "SELECT count(*)=2 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
                AND ((entry.seqno=0 AND entry.name='collection')
                  OR (entry.seqno=1 AND entry.name='target_item_id')) THEN 1 END)=2
             FROM pragma_index_list('{TABLE}') AS idx,
                  pragma_index_xinfo(idx.name) AS entry
             WHERE idx.name='{INDEX}' AND idx.\"unique\"=0 AND entry.key=1"
    );
    let reverse = flag(c, &reverse_sql)?;
    if !reverse {
        return Err(incompatible("unexpected reverse index"));
    }

    let triggers_sql = format!(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema
             WHERE type='trigger' AND tbl_name='{TABLE}' COLLATE NOCASE)"
    );
    let triggers = flag(c, &triggers_sql)?;
    if triggers {
        return Err(incompatible("unexpected triggers"));
    }
    Ok(true)
}

fn flag(c: &Connection, sql: &str) -> Result<bool> {
    Ok(c.query_row(sql, [], |row| row.get::<_, Option<bool>>(0))?
        .unwrap_or(false))
}

fn incompatible(reason: &str) -> Error {
    Error::UnsupportedSchema(format!("graph storage: {reason}"))
}
