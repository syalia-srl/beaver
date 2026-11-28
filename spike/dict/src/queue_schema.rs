use crate::{Error, Result};
use rusqlite::{Connection, OptionalExtension};

pub(crate) fn initialize(c: &Connection, write: bool) -> Result<bool> {
    let kind: Option<String> = c
        .query_row(
            "SELECT type FROM sqlite_schema WHERE name='__beaver_priority_queues__' COLLATE NOCASE",
            [],
            |row| row.get(0),
        )
        .optional()?;
    match kind.as_deref() {
        Some("table") => {}
        None if !write => return Ok(false),
        None => c.execute_batch(
            "CREATE TABLE __beaver_priority_queues__(
                queue_name TEXT NOT NULL, priority REAL NOT NULL,
                timestamp REAL NOT NULL, data TEXT NOT NULL
            )",
        )?,
        _ => return Err(incompatible("expected a table")),
    }

    let columns: bool = c.query_row(
        "SELECT count(*)=4 AND count(CASE WHEN \"notnull\"=1 AND pk=0 AND hidden=0
            AND ((cid=0 AND name='queue_name' AND upper(type)='TEXT')
              OR (cid=1 AND name='priority' AND upper(type)='REAL')
              OR (cid=2 AND name='timestamp' AND upper(type)='REAL')
              OR (cid=3 AND name='data' AND upper(type)='TEXT')) THEN 1 END)=4
         FROM pragma_table_xinfo('__beaver_priority_queues__')",
        [],
        |row| row.get(0),
    )?;
    if !columns {
        return Err(incompatible("unexpected columns"));
    }

    let index_exists: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='idx_priority_queue_order' COLLATE NOCASE)",
        [], |row| row.get(0),
    )?;
    if !index_exists {
        if !write {
            return Ok(false);
        }
        c.execute_batch(
            "CREATE INDEX idx_priority_queue_order
             ON __beaver_priority_queues__(queue_name, priority ASC, timestamp ASC)",
        )?;
    }
    let index: bool = c.query_row(
        "SELECT count(*)=3 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
            AND ((entry.seqno=0 AND entry.name='queue_name')
              OR (entry.seqno=1 AND entry.name='priority')
              OR (entry.seqno=2 AND entry.name='timestamp')) THEN 1 END)=3
         FROM pragma_index_list('__beaver_priority_queues__') AS idx,
              pragma_index_xinfo(idx.name) AS entry
         WHERE idx.name='idx_priority_queue_order' COLLATE NOCASE
           AND idx.partial=0 AND idx.\"unique\"=0 AND entry.key=1",
        [],
        |row| row.get(0),
    )?;
    if !index {
        return Err(incompatible("unexpected order index"));
    }
    Ok(true)
}

fn incompatible(reason: &str) -> Error {
    Error::UnsupportedSchema(format!("priority queue: {reason}"))
}
