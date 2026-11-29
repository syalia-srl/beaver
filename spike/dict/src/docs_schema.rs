use crate::{Error, Result};
use rusqlite::{Connection, OptionalExtension};

const DOCUMENTS_TABLE: &str = "CREATE TABLE __beaver_documents__(
    collection TEXT NOT NULL, item_id TEXT NOT NULL, data TEXT NOT NULL,
    PRIMARY KEY (collection, item_id)
)";
const FTS_TABLE: &str = "CREATE VIRTUAL TABLE __beaver_fts_index__ USING fts5(
    collection, item_id, field_path, field_content, tokenize = 'porter'
)";
const TRIGRAMS_TABLE: &str = "CREATE TABLE __beaver_trigrams__(
    collection TEXT NOT NULL, item_id TEXT NOT NULL, trigram TEXT NOT NULL,
    PRIMARY KEY (collection, item_id, trigram)
)";
const TRIGRAM_INDEX: &str =
    "CREATE INDEX idx_trigram_lookup ON __beaver_trigrams__ (collection, trigram)";
const LOOKUP_EXISTS: &str = "SELECT EXISTS(SELECT 1 FROM sqlite_schema
     WHERE type='index' AND name='idx_trigram_lookup')";
const FTS_SCHEMA: &str = "SELECT coalesce(sql, '') FROM sqlite_schema
     WHERE name='__beaver_fts_index__' COLLATE NOCASE";
const DOCUMENT_COLUMNS: &str = "SELECT count(*)=3 AND count(CASE WHEN
        (cid=0 AND name='collection' AND upper(type)='TEXT'
            AND \"notnull\"=1 AND pk=1)
     OR (cid=1 AND name='item_id' AND upper(type)='TEXT'
            AND \"notnull\"=1 AND pk=2)
     OR (cid=2 AND name='data' AND upper(type)='TEXT'
            AND \"notnull\"=1 AND pk=0)
     THEN 1 END)=3
     FROM pragma_table_xinfo('__beaver_documents__') WHERE hidden=0";
const DOCUMENT_PRIMARY: &str =
    "SELECT count(*)=2 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
        AND ((entry.seqno=0 AND entry.name='collection')
          OR (entry.seqno=1 AND entry.name='item_id')) THEN 1 END)=2
     FROM pragma_index_list('__beaver_documents__') AS idx,
          pragma_index_xinfo(idx.name) AS entry
     WHERE idx.origin='pk' AND idx.\"unique\"=1 AND entry.key=1";
const DOCUMENT_TRIGGERS: &str = "SELECT EXISTS(SELECT 1 FROM sqlite_schema
     WHERE type='trigger' AND tbl_name='__beaver_documents__' COLLATE NOCASE)";
const FTS_COLUMNS: &str = "SELECT count(*)=4 AND count(CASE WHEN
        (cid=0 AND name='collection' AND hidden=0)
     OR (cid=1 AND name='item_id' AND hidden=0)
     OR (cid=2 AND name='field_path' AND hidden=0)
     OR (cid=3 AND name='field_content' AND hidden=0)
     THEN 1 END)=4
     FROM pragma_table_xinfo('__beaver_fts_index__') WHERE hidden=0";
const TRIGRAM_COLUMNS: &str = "SELECT count(*)=3 AND count(CASE WHEN
        (cid=0 AND name='collection' AND upper(type)='TEXT'
            AND \"notnull\"=1 AND pk=1)
     OR (cid=1 AND name='item_id' AND upper(type)='TEXT'
            AND \"notnull\"=1 AND pk=2)
     OR (cid=2 AND name='trigram' AND upper(type)='TEXT'
            AND \"notnull\"=1 AND pk=3)
     THEN 1 END)=3
     FROM pragma_table_xinfo('__beaver_trigrams__') WHERE hidden=0";
const TRIGRAM_PRIMARY: &str =
    "SELECT count(*)=3 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
        AND ((entry.seqno=0 AND entry.name='collection')
          OR (entry.seqno=1 AND entry.name='item_id')
          OR (entry.seqno=2 AND entry.name='trigram')) THEN 1 END)=3
     FROM pragma_index_list('__beaver_trigrams__') AS idx,
          pragma_index_xinfo(idx.name) AS entry
     WHERE idx.origin='pk' AND idx.\"unique\"=1 AND entry.key=1";
const LOOKUP_INDEX: &str =
    "SELECT count(*)=2 AND count(CASE WHEN entry.coll='BINARY' AND entry.desc=0
        AND ((entry.seqno=0 AND entry.name='collection')
          OR (entry.seqno=1 AND entry.name='trigram')) THEN 1 END)=2
     FROM pragma_index_list('__beaver_trigrams__') AS idx,
          pragma_index_xinfo(idx.name) AS entry
     WHERE idx.name='idx_trigram_lookup' AND idx.origin='c'
       AND idx.\"unique\"=0 AND entry.key=1";

/// Match the released document tables: the JSON rows, the FTS5 index and the
/// trigram side table. A missing table is created on a writable open, so the
/// slice is additive; a foreign shape is refused instead of used.
pub(crate) fn initialize(c: &Connection, write: bool) -> Result<bool> {
    for (table, create) in [
        ("__beaver_documents__", DOCUMENTS_TABLE),
        ("__beaver_fts_index__", FTS_TABLE),
        ("__beaver_trigrams__", TRIGRAMS_TABLE),
    ] {
        if missing(c, table)? {
            if !write {
                return Ok(false);
            }
            c.execute_batch(create)?;
        }
    }
    if !flag(c, LOOKUP_EXISTS)? {
        if !write {
            return Ok(false);
        }
        c.execute_batch(TRIGRAM_INDEX)?;
    }
    check_documents(c)?;
    check_fts(c)?;
    check_trigrams(c)?;
    check_trigram_index(c)?;
    Ok(true)
}

fn flag(c: &Connection, sql: &str) -> Result<bool> {
    let value = c.query_row(sql, [], |row| row.get(0))?;
    Ok(value)
}

fn text(c: &Connection, sql: &str) -> Result<String> {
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

fn check_documents(c: &Connection) -> Result<()> {
    if !flag(c, DOCUMENT_COLUMNS)? {
        return Err(incompatible("unexpected document columns"));
    }
    if !flag(c, DOCUMENT_PRIMARY)? {
        return Err(incompatible("unexpected document primary key"));
    }
    if flag(c, DOCUMENT_TRIGGERS)? {
        return Err(incompatible("unexpected document triggers"));
    }
    Ok(())
}

fn check_fts(c: &Connection) -> Result<()> {
    let sql = text(c, FTS_SCHEMA)?;
    let normalized: String = sql
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| if c == '"' { '\'' } else { c })
        .collect();
    if !normalized.starts_with("createvirtualtable")
        || !normalized.contains("usingfts5(collection,item_id,field_path,field_content")
        || !normalized.contains("tokenize='porter'")
    {
        return Err(incompatible("unexpected fts index definition"));
    }
    if !flag(c, FTS_COLUMNS)? {
        return Err(incompatible("unexpected fts columns"));
    }
    Ok(())
}

fn check_trigrams(c: &Connection) -> Result<()> {
    if !flag(c, TRIGRAM_COLUMNS)? {
        return Err(incompatible("unexpected trigram columns"));
    }
    if !flag(c, TRIGRAM_PRIMARY)? {
        return Err(incompatible("unexpected trigram primary key"));
    }
    Ok(())
}

fn check_trigram_index(c: &Connection) -> Result<()> {
    if !flag(c, LOOKUP_INDEX)? {
        return Err(incompatible("unexpected trigram lookup index"));
    }
    Ok(())
}

fn incompatible(reason: &str) -> Error {
    Error::UnsupportedSchema(format!("documents: {reason}"))
}
