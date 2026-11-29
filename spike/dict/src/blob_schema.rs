use crate::{Error, Result};
use rusqlite::{Connection, OptionalExtension};

/// Match the released `__beaver_blobs__` table: a rowid table with a composite
/// primary key over the store and key, a NOT NULL payload and nullable JSON
/// metadata text. There is no side table and no index beyond the primary key.
pub(crate) fn initialize(c: &Connection, write: bool) -> Result<bool> {
    let kind: Option<String> = c
        .query_row(
            "SELECT type FROM sqlite_schema WHERE name='__beaver_blobs__' COLLATE NOCASE",
            [],
            |row| row.get(0),
        )
        .optional()?;
    match kind.as_deref() {
        Some("table") => {}
        None if !write => return Ok(false),
        None => c.execute_batch(
            "CREATE TABLE __beaver_blobs__(
                store_name TEXT NOT NULL, key TEXT NOT NULL,
                data BLOB NOT NULL, metadata TEXT,
                PRIMARY KEY (store_name, key)
            )",
        )?,
        _ => return Err(incompatible("expected a table")),
    }

    let columns: bool = c.query_row(
        "SELECT count(*)=4 AND count(CASE WHEN
            (cid=0 AND name='store_name' AND upper(type)='TEXT'
                AND \"notnull\"=1 AND pk=1)
         OR (cid=1 AND name='key' AND upper(type)='TEXT'
                AND \"notnull\"=1 AND pk=2)
         OR (cid=2 AND name='data' AND upper(type)='BLOB'
                AND \"notnull\"=1 AND pk=0)
         OR (cid=3 AND name='metadata' AND upper(type)='TEXT'
                AND \"notnull\"=0 AND pk=0)
         THEN 1 END)=4
         FROM pragma_table_xinfo('__beaver_blobs__')",
        [],
        |row| row.get(0),
    )?;
    if !columns {
        return Err(incompatible("unexpected columns"));
    }

    let primary: bool = c.query_row(
        "SELECT count(*)=2 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
            AND ((entry.seqno=0 AND entry.name='store_name')
              OR (entry.seqno=1 AND entry.name='key')) THEN 1 END)=2
         FROM pragma_index_list('__beaver_blobs__') AS idx,
              pragma_index_xinfo(idx.name) AS entry
         WHERE idx.origin='pk' AND idx.\"unique\"=1 AND entry.key=1",
        [],
        |row| row.get(0),
    )?;
    if !primary {
        return Err(incompatible("unexpected primary key"));
    }

    let triggers: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema
         WHERE type='trigger' AND tbl_name='__beaver_blobs__' COLLATE NOCASE)",
        [],
        |row| row.get(0),
    )?;
    if triggers {
        return Err(incompatible("unexpected triggers"));
    }
    Ok(true)
}

fn incompatible(reason: &str) -> Error {
    Error::UnsupportedSchema(format!("blob store: {reason}"))
}
