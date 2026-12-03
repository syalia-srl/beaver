use crate::{Error, Result};
use rusqlite::{Connection, OptionalExtension};

const VECTORS_TABLE: &str = "CREATE TABLE __beaver_vectors__(
    collection TEXT NOT NULL, item_id TEXT NOT NULL, vector BLOB NOT NULL,
    metadata TEXT, PRIMARY KEY (collection, item_id)
)";
const CONFIG_TABLE: &str = "CREATE TABLE __beaver_vector_config__(
    collection TEXT NOT NULL PRIMARY KEY, dim INTEGER NOT NULL,
    metric TEXT NOT NULL, m INTEGER NOT NULL,
    ef_construction INTEGER NOT NULL, seed INTEGER NOT NULL,
    next_node INTEGER NOT NULL, exact_bytes INTEGER NOT NULL,
    code_scale REAL NOT NULL, precision TEXT NOT NULL
)";
const NODES_TABLE: &str = "CREATE TABLE __beaver_vector_nodes__(
    collection TEXT NOT NULL, node INTEGER NOT NULL, item_id TEXT NOT NULL,
    level INTEGER NOT NULL, links BLOB NOT NULL, code BLOB NOT NULL,
    deleted INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (collection, node)
)";
const NODE_ITEM: &str = "CREATE UNIQUE INDEX idx_vector_node_item
    ON __beaver_vector_nodes__ (collection, item_id) WHERE deleted = 0";
const CALIBRATION_TABLE: &str = "CREATE TABLE __beaver_vector_calibration__(
    collection TEXT NOT NULL, k INTEGER NOT NULL, ef INTEGER NOT NULL,
    recall REAL NOT NULL, recall_sd REAL NOT NULL, p95_us INTEGER NOT NULL,
    samples INTEGER NOT NULL, measured_at TEXT NOT NULL,
    count_at INTEGER NOT NULL, PRIMARY KEY (collection, k, ef)
)";

const NODE_ITEM_EXISTS: &str = "SELECT EXISTS(SELECT 1 FROM sqlite_schema
     WHERE type='index' AND name='idx_vector_node_item')";

const VECTOR_TRIGGERS: &str = "SELECT EXISTS(SELECT 1 FROM sqlite_schema
     WHERE type='trigger' AND tbl_name='__beaver_vectors__' COLLATE NOCASE)";

const VECTOR_COLUMNS: &str = "SELECT count(*)=4 AND count(CASE WHEN
        (cid=0 AND name='collection' AND upper(type)='TEXT'
            AND \"notnull\"=1 AND pk=1)
     OR (cid=1 AND name='item_id' AND upper(type)='TEXT'
            AND \"notnull\"=1 AND pk=2)
     OR (cid=2 AND name='vector' AND upper(type)='BLOB'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=3 AND name='metadata' AND upper(type)='TEXT'
            AND \"notnull\"=0 AND pk=0)
     THEN 1 END)=4
     FROM pragma_table_xinfo('__beaver_vectors__') WHERE hidden=0";
const VECTOR_PRIMARY: &str =
    "SELECT count(*)=2 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
        AND ((entry.seqno=0 AND entry.name='collection')
          OR (entry.seqno=1 AND entry.name='item_id')) THEN 1 END)=2
     FROM pragma_index_list('__beaver_vectors__') AS idx,
          pragma_index_xinfo(idx.name) AS entry
     WHERE idx.origin='pk' AND idx.\"unique\"=1 AND entry.key=1";

const CONFIG_COLUMNS: &str = "SELECT count(*)=10 AND count(CASE WHEN
        (cid=0 AND name='collection' AND upper(type)='TEXT'
            AND \"notnull\"=1 AND pk=1)
     OR (cid=1 AND name='dim' AND upper(type)='INTEGER'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=2 AND name='metric' AND upper(type)='TEXT'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=3 AND name='m' AND upper(type)='INTEGER'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=4 AND name='ef_construction' AND upper(type)='INTEGER'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=5 AND name='seed' AND upper(type)='INTEGER'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=6 AND name='next_node' AND upper(type)='INTEGER'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=7 AND name='exact_bytes' AND upper(type)='INTEGER'
            AND \"notnull\"=1 AND pk=0)
     THEN 1 END)=8
     FROM pragma_table_xinfo('__beaver_vector_config__') WHERE hidden=0";
const CONFIG_PRIMARY: &str =
    "SELECT count(*)=1 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
        AND entry.seqno=0 AND entry.name='collection' THEN 1 END)=1
     FROM pragma_index_list('__beaver_vector_config__') AS idx,
          pragma_index_xinfo(idx.name) AS entry
     WHERE idx.origin='pk' AND idx.\"unique\"=1 AND entry.key=1";

const NODE_COLUMNS: &str = "SELECT count(*)=7 AND count(CASE WHEN
        (cid=0 AND name='collection' AND upper(type)='TEXT'
            AND \"notnull\"=1 AND pk=1)
     OR (cid=1 AND name='node' AND upper(type)='INTEGER'
            AND \"notnull\"=1 AND pk=2)
     OR (cid=2 AND name='item_id' AND upper(type)='TEXT'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=3 AND name='level' AND upper(type)='INTEGER'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=4 AND name='links' AND upper(type)='BLOB'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=5 AND name='code' AND upper(type)='BLOB'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=6 AND name='deleted' AND upper(type)='INTEGER'
            AND \"notnull\"=1 AND pk=0)
     THEN 1 END)=7
     FROM pragma_table_xinfo('__beaver_vector_nodes__') WHERE hidden=0";
const NODE_PRIMARY: &str =
    "SELECT count(*)=2 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
        AND ((entry.seqno=0 AND entry.name='collection')
          OR (entry.seqno=1 AND entry.name='node')) THEN 1 END)=2
     FROM pragma_index_list('__beaver_vector_nodes__') AS idx,
          pragma_index_xinfo(idx.name) AS entry
     WHERE idx.origin='pk' AND idx.\"unique\"=1 AND entry.key=1";
const NODE_ITEM_INDEX: &str =
    "SELECT count(*)=2 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
        AND ((entry.seqno=0 AND entry.name='collection')
          OR (entry.seqno=1 AND entry.name='item_id')) THEN 1 END)=2
     FROM pragma_index_list('__beaver_vector_nodes__') AS idx,
          pragma_index_xinfo(idx.name) AS entry
     WHERE idx.name='idx_vector_node_item' AND idx.origin='c'
       AND idx.\"unique\"=1 AND entry.key=1";
const NODE_ITEM_PARTIAL: &str =
    "SELECT \"partial\" FROM pragma_index_list('__beaver_vector_nodes__')
     WHERE name='idx_vector_node_item'";

const CALIBRATION_COLUMNS: &str = "SELECT count(*)=9 AND count(CASE WHEN
        (cid=0 AND name='collection' AND upper(type)='TEXT'
            AND \"notnull\"=1 AND pk=1)
     OR (cid=1 AND name='k' AND upper(type)='INTEGER'
            AND \"notnull\"=1 AND pk=2)
     OR (cid=2 AND name='ef' AND upper(type)='INTEGER'
            AND \"notnull\"=1 AND pk=3)
     OR (cid=3 AND name='recall' AND upper(type)='REAL'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=4 AND name='recall_sd' AND upper(type)='REAL'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=5 AND name='p95_us' AND upper(type)='INTEGER'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=6 AND name='samples' AND upper(type)='INTEGER'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=7 AND name='measured_at' AND upper(type)='TEXT'
            AND \"notnull\"=1 AND pk=0)
     OR (cid=8 AND name='count_at' AND upper(type)='INTEGER'
            AND \"notnull\"=1 AND pk=0)
     THEN 1 END)=9
     FROM pragma_table_xinfo('__beaver_vector_calibration__') WHERE hidden=0";
const CALIBRATION_PRIMARY: &str =
    "SELECT count(*)=3 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
        AND ((entry.seqno=0 AND entry.name='collection')
          OR (entry.seqno=1 AND entry.name='k')
          OR (entry.seqno=2 AND entry.name='ef')) THEN 1 END)=3
     FROM pragma_index_list('__beaver_vector_calibration__') AS idx,
          pragma_index_xinfo(idx.name) AS entry
     WHERE idx.origin='pk' AND idx.\"unique\"=1 AND entry.key=1";

/// Match the released vector tables: the values 2.5 wrote, the configuration,
/// the graph and the calibration. A missing table is created on a writable
/// open, so the slice is additive; a foreign shape is refused instead of used.
pub(crate) fn initialize(c: &Connection, write: bool) -> Result<bool> {
    for (table, create) in [
        ("__beaver_vectors__", VECTORS_TABLE),
        ("__beaver_vector_config__", CONFIG_TABLE),
        ("__beaver_vector_nodes__", NODES_TABLE),
        ("__beaver_vector_calibration__", CALIBRATION_TABLE),
    ] {
        if missing(c, table)? {
            if !write {
                return Ok(false);
            }
            c.execute_batch(create)?;
        }
    }
    if !flag(c, NODE_ITEM_EXISTS)? {
        if !write {
            return Ok(false);
        }
        c.execute_batch(NODE_ITEM)?;
    }
    check_vectors(c)?;
    check_config(c)?;
    check_nodes(c)?;
    check_calibration(c)?;
    Ok(true)
}

/// Released 2.5 retains the projection after clearing a collection. A
/// projection is legacy state even with no buckets. Bare tables and orphan
/// buckets do not establish that a collection was configured by 2.5.
pub(crate) fn legacy_lsh(c: &Connection, collection: &str) -> Result<bool> {
    let shape: bool = c.query_row(
        "SELECT (SELECT count(*) FROM sqlite_schema WHERE type='table'
                    AND name IN ('__beaver_lsh_config__', '__beaver_lsh_index__'))=2
            AND EXISTS(SELECT 1 FROM pragma_table_xinfo('__beaver_lsh_config__')
                        WHERE name='collection' AND pk=1)
            AND EXISTS(SELECT 1 FROM pragma_table_xinfo('__beaver_lsh_config__')
                        WHERE name='hyperplanes' AND upper(type)='BLOB')
            AND (SELECT count(*) FROM pragma_table_xinfo('__beaver_lsh_index__')
                    WHERE (name='collection' AND pk=1) OR (name='bucket_id' AND pk=2)
                       OR (name='item_id' AND pk=3))=3",
        [],
        |row| row.get(0),
    )?;
    if !shape {
        return Ok(false);
    }
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM __beaver_lsh_config__
            WHERE collection=? AND typeof(hyperplanes)='blob'
              AND length(hyperplanes)>0 AND length(hyperplanes)%4=0)",
        [collection],
        |row| row.get(0),
    )?)
}

fn flag(c: &Connection, sql: &str) -> Result<bool> {
    let value = c.query_row(sql, [], |row| row.get(0))?;
    Ok(value)
}

fn missing(c: &Connection, name: &str) -> Result<bool> {
    let sql = format!("SELECT type FROM sqlite_schema WHERE name='{name}' COLLATE NOCASE");
    let kind: Option<String> = c.query_row(&sql, [], |row| row.get(0)).optional()?;
    match kind.as_deref() {
        None => Ok(true),
        Some("table") => Ok(false),
        Some(_) => Err(incompatible(&format!("{name} is not a table"))),
    }
}

fn check_vectors(c: &Connection) -> Result<()> {
    if !flag(c, VECTOR_COLUMNS)? {
        return Err(incompatible("unexpected vector columns"));
    }
    if !flag(c, VECTOR_PRIMARY)? {
        return Err(incompatible("unexpected vector primary key"));
    }
    if flag(c, VECTOR_TRIGGERS)? {
        return Err(incompatible("unexpected vector triggers"));
    }
    Ok(())
}

fn check_config(c: &Connection) -> Result<()> {
    if !flag(c, CONFIG_COLUMNS)? {
        return Err(incompatible("unexpected vector config columns"));
    }
    if !flag(c, CONFIG_PRIMARY)? {
        return Err(incompatible("unexpected vector config primary key"));
    }
    Ok(())
}

fn check_nodes(c: &Connection) -> Result<()> {
    if !flag(c, NODE_COLUMNS)? {
        return Err(incompatible("unexpected vector node columns"));
    }
    if !flag(c, NODE_PRIMARY)? {
        return Err(incompatible("unexpected vector node primary key"));
    }
    if !flag(c, NODE_ITEM_INDEX)? {
        return Err(incompatible("unexpected vector node item index"));
    }
    let partial: Option<i64> = c
        .query_row(NODE_ITEM_PARTIAL, [], |row| row.get(0))
        .optional()?;
    if partial != Some(1) {
        return Err(incompatible("vector node item index must be partial"));
    }
    Ok(())
}

fn check_calibration(c: &Connection) -> Result<()> {
    if !flag(c, CALIBRATION_COLUMNS)? {
        return Err(incompatible("unexpected vector calibration columns"));
    }
    if !flag(c, CALIBRATION_PRIMARY)? {
        return Err(incompatible("unexpected vector calibration primary key"));
    }
    Ok(())
}

fn incompatible(reason: &str) -> Error {
    Error::UnsupportedSchema(format!("vectors: {reason}"))
}
