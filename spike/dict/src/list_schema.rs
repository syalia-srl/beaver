use crate::{Error, Result};
use rusqlite::{Connection, OptionalExtension};

const TABLE: &str = "__beaver_lists__";

pub(crate) fn initialize(c: &Connection, write: bool) -> Result<bool> {
    let table_type: Option<String> = c
        .query_row(
            "SELECT type FROM sqlite_schema WHERE name=? COLLATE NOCASE",
            [TABLE],
            |row| row.get(0),
        )
        .optional()?;
    let create = match table_type.as_deref() {
        Some("table") => false,
        Some(_) => return Err(incompatible("expected a table")),
        None => true,
    };
    if !create && has_real_order(c)? {
        return Err(Error::UnsupportedSchema(format!(
            "{TABLE}: historical REAL ordering. Copy to a new file with Rust \
             recover_real_lists or Python beaver_spike.migrate.recover_real_lists. \
             For a foreign schema, preserve the original and export from a SQLite \
             backup using the original application before importing into a new database."
        )));
    }
    if create {
        if !write {
            return Ok(false);
        }
        c.execute_batch(
            "CREATE TABLE __beaver_lists__(
                list_name TEXT NOT NULL, item_order TEXT NOT NULL, item_value TEXT NOT NULL,
                PRIMARY KEY(list_name,item_order))",
        )?;
    }
    let compatible_columns: bool = c.query_row(
        "SELECT count(*)=3 AND count(CASE WHEN upper(type)='TEXT' AND \"notnull\"=1
            AND hidden=0 AND ((cid=0 AND name='list_name' AND pk=1)
                OR (cid=1 AND name='item_order' AND pk=2)
                OR (cid=2 AND name='item_value' AND pk=0)) THEN 1 END)=3
         FROM pragma_table_xinfo(?)",
        [TABLE],
        |row| row.get(0),
    )?;
    if !compatible_columns {
        return Err(incompatible("unexpected columns"));
    }
    let compatible_index: bool = c.query_row(
        "SELECT count(*)=2 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
             AND ((entry.seqno=0 AND entry.name='list_name')
               OR (entry.seqno=1 AND entry.name='item_order')) THEN 1 END)=2
         FROM pragma_index_list(?) AS idx, pragma_index_xinfo(idx.name) AS entry
         WHERE idx.origin='pk' AND entry.key=1",
        [TABLE],
        |row| row.get(0),
    )?;
    let rowid_and_no_triggers: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_list WHERE schema='main'
                        AND name=?1 COLLATE NOCASE AND type='table' AND wr=0)
            AND NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger' AND tbl_name=?1 COLLATE NOCASE)",
        [TABLE],
        |row| row.get(0),
    )?;
    if !compatible_index || !rowid_and_no_triggers {
        return Err(incompatible(
            "expected a binary primary key, rowid, and no triggers",
        ));
    }
    Ok(true)
}

fn incompatible(reason: &str) -> Error {
    Error::UnsupportedSchema(format!("{TABLE}: {reason}"))
}

pub(crate) fn has_real_order(c: &Connection) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1 COLLATE NOCASE AND type='table')
            AND EXISTS(SELECT 1 FROM pragma_table_xinfo(?1)
                       WHERE name='item_order' COLLATE NOCASE AND upper(type)='REAL')",
        [TABLE],
        |row| row.get(0),
    )?)
}
