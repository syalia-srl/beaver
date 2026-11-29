use crate::{Error, Result, field_index};
use rusqlite::{Connection, OptionalExtension, params};

pub(crate) const TABLE: &str = "__beaver_logs__";
pub(crate) const ORDER_INDEX: &str = "idx_logs_timestamp";
/// One row per log whose field index provably projected every payload row and
/// saw no payload write since. Any INSERT, UPDATE, DELETE or REPLACE against
/// `__beaver_logs__` deletes the row through the triggers below, from whichever
/// connection or process issues it, so a raw edit cannot leave a count-only
/// proof behind. A file written before these triggers existed carries no row
/// and is scanned until a full `reindex` restores it.
pub(crate) const COVERAGE: &str = "__beaver_log_coverage__";

const COVERAGE_DDL: &str = "CREATE TABLE __beaver_log_coverage__ (
    log_name TEXT NOT NULL PRIMARY KEY
)";

/// `(name, event, body)`. The bodies name every log a statement touches, so an
/// UPDATE that moves a row between logs clears both stamps.
const TRIGGERS: [(&str, &str, &str); 3] = [
    (
        "trg_logs_coverage_insert",
        "AFTER INSERT ON __beaver_logs__",
        "DELETE FROM __beaver_log_coverage__ WHERE log_name = NEW.log_name;",
    ),
    (
        "trg_logs_coverage_update",
        "AFTER UPDATE ON __beaver_logs__",
        "DELETE FROM __beaver_log_coverage__ WHERE log_name IN (OLD.log_name, NEW.log_name);",
    ),
    (
        "trg_logs_coverage_delete",
        "AFTER DELETE ON __beaver_logs__",
        "DELETE FROM __beaver_log_coverage__ WHERE log_name = OLD.log_name;",
    ),
];

fn trigger_ddl(name: &str, event: &str, body: &str) -> String {
    format!("CREATE TRIGGER {name} {event} BEGIN {body} END")
}

/// Whitespace and case do not change what a trigger does, so they are the only
/// differences allowed against the DDL this engine wrote.
fn collapsed(sql: &str) -> String {
    sql.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

pub(crate) fn initialize(c: &Connection, write: bool) -> Result<bool> {
    let kind: Option<String> = c
        .query_row(
            "SELECT type FROM sqlite_schema WHERE name=? COLLATE NOCASE",
            [TABLE],
            |row| row.get(0),
        )
        .optional()?;
    match kind.as_deref() {
        Some("table") => {}
        Some(_) => return Err(incompatible("expected a table")),
        None if !write => return Ok(false),
        None => c.execute_batch(
            "CREATE TABLE __beaver_logs__ (
                 log_name TEXT NOT NULL,
                 timestamp REAL NOT NULL,
                 data TEXT NOT NULL,
                 PRIMARY KEY (log_name, timestamp)
             )",
        )?,
    }

    let columns: bool = c.query_row(
        "SELECT count(*)=3 AND count(CASE WHEN hidden=0
            AND ((cid=0 AND name='log_name' AND upper(type)='TEXT' AND \"notnull\"=1 AND pk=1)
              OR (cid=1 AND name='timestamp' AND upper(type)='REAL' AND \"notnull\"=1 AND pk=2)
              OR (cid=2 AND name='data' AND upper(type)='TEXT' AND \"notnull\"=1 AND pk=0))
            THEN 1 END)=3
         FROM pragma_table_xinfo('__beaver_logs__')",
        [],
        |row| row.get(0),
    )?;
    if !columns {
        return Err(incompatible("unexpected columns"));
    }
    if !same_columns(&key_index(c, TABLE, true)?, &["log_name", "timestamp"]) {
        return Err(incompatible("primary key changed"));
    }

    let exists: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=? COLLATE NOCASE)",
        [ORDER_INDEX],
        |row| row.get(0),
    )?;
    if !exists {
        if !write {
            return Ok(false);
        }
        c.execute_batch(
            "CREATE INDEX idx_logs_timestamp ON __beaver_logs__ (log_name, timestamp)",
        )?;
    }
    let (unique, partial, columns): (bool, bool, Vec<String>) = c.query_row(
        "SELECT \"unique\", partial, (SELECT group_concat(name, ',')
            FROM (SELECT name FROM pragma_index_info(?) ORDER BY seqno))
         FROM pragma_index_list(?) WHERE name=? COLLATE NOCASE",
        params![ORDER_INDEX, TABLE, ORDER_INDEX],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get::<_, String>(2)?
                    .split(',')
                    .map(str::to_owned)
                    .collect(),
            ))
        },
    )?;
    if unique || partial || !same_columns(&columns, &["log_name", "timestamp"]) {
        return Err(incompatible("unexpected order index"));
    }
    if !coverable(c, write)? {
        return Ok(false);
    }
    if !field_index::initialize(c, write)? {
        return Ok(false);
    }
    Ok(true)
}

/// The coverage stamp proves that no payload write bypassed the field index
/// since it was completed. Its triggers are the only thing that maintains it
/// against plain SQLite writers, so both the table and the triggers are part of
/// the schema this engine accepts. A file written before they existed needs one
/// full `reindex` to earn the stamp; until then filtered reads scan.
fn coverable(c: &Connection, write: bool) -> Result<bool> {
    match object_kind(c, COVERAGE)?.as_deref() {
        Some("table") => {}
        Some(_) => return Err(incompatible("coverage stamp is not a table")),
        None if !write => return Ok(false),
        None => c.execute_batch(COVERAGE_DDL)?,
    }
    let columns: bool = c.query_row(
        "SELECT count(*)=1 AND count(CASE WHEN hidden=0
            AND cid=0 AND name='log_name' AND upper(type)='TEXT'
            AND \"notnull\"=1 AND pk=1 THEN 1 END)=1
         FROM pragma_table_xinfo('__beaver_log_coverage__')",
        [],
        |row| row.get(0),
    )?;
    if !columns {
        return Err(incompatible("coverage stamp has unexpected columns"));
    }
    if !same_columns(&key_index(c, COVERAGE, true)?, &["log_name"]) {
        return Err(incompatible("coverage stamp primary key changed"));
    }
    for (name, event, body) in TRIGGERS {
        match object_kind(c, name)?.as_deref() {
            Some("trigger") => {
                let sql: String = c.query_row(
                    "SELECT sql FROM sqlite_schema WHERE name=? COLLATE NOCASE AND type='trigger'",
                    [name],
                    |row| row.get(0),
                )?;
                if collapsed(&sql) != collapsed(&trigger_ddl(name, event, body)) {
                    return Err(incompatible(&format!("unexpected trigger {name}")));
                }
            }
            Some(_) => return Err(incompatible(&format!("{name} is not a trigger"))),
            None if !write => return Ok(false),
            None => c.execute_batch(&trigger_ddl(name, event, body))?,
        }
    }
    Ok(true)
}

/// Whether this log's index still covers every payload row it projects.
pub(crate) fn covered(c: &Connection, name: &str) -> Result<bool> {
    Ok(c.prepare_cached(&format!(
        "SELECT EXISTS(SELECT 1 FROM {COVERAGE} WHERE log_name=?)"
    ))?
    .query_row([name], |row| row.get(0))?)
}

/// Restore the stamp a payload write removed, after the index writer projected
/// the row it wrote. Callers do this while the log was already covered, or when
/// the log was empty and unindexed and this append projected its only row, so
/// an external writer's earlier change keeps its log untrusted.
pub(crate) fn mark_covered(c: &Connection, name: &str) -> Result<()> {
    c.prepare_cached(&format!(
        "INSERT OR IGNORE INTO {COVERAGE} (log_name) VALUES (?)"
    ))?
    .execute([name])?;
    Ok(())
}

fn object_kind(c: &Connection, name: &str) -> Result<Option<String>> {
    Ok(c.query_row(
        "SELECT type FROM sqlite_schema WHERE name=? COLLATE NOCASE",
        [name],
        |row| row.get(0),
    )
    .optional()?)
}

fn incompatible(reason: &str) -> Error {
    Error::UnsupportedSchema(format!("log: {reason}"))
}

fn key_index(c: &Connection, table: &str, primary: bool) -> Result<Vec<String>> {
    let origin = if primary { "pk" } else { "c" };
    let mut statement = c.prepare(
        "SELECT name FROM pragma_index_list(?) WHERE origin=? AND partial=0 AND \"unique\"=1 ORDER BY seq",
    )?;
    let names: Vec<String> = statement
        .query_map(params![table, origin], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    match names.as_slice() {
        [name] => {
            let mut statement =
                c.prepare("SELECT name FROM pragma_index_info(?) ORDER BY seqno")?;
            Ok(statement
                .query_map([name], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        }
        [] => Ok(Vec::new()),
        _ => Err(incompatible("several key indexes")),
    }
}

fn same_columns(actual: &[String], expected: &[&str]) -> bool {
    actual.len() == expected.len()
        && actual
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual == expected)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "log_schema_coverage_tests.rs"]
mod coverage_tests;
