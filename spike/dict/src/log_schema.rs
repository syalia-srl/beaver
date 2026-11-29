use crate::{Error, Result, field_index};
use rusqlite::{Connection, OptionalExtension, params};

pub(crate) const TABLE: &str = "__beaver_logs__";
pub(crate) const ORDER_INDEX: &str = "idx_logs_timestamp";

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
    if !same_columns(&key_index(c, true)?, &["log_name", "timestamp"]) {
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
    if !field_index::initialize(c, write)? {
        return Ok(false);
    }
    Ok(true)
}

fn incompatible(reason: &str) -> Error {
    Error::UnsupportedSchema(format!("log: {reason}"))
}

fn key_index(c: &Connection, primary: bool) -> Result<Vec<String>> {
    let origin = if primary { "pk" } else { "c" };
    let mut statement = c.prepare(
        "SELECT name FROM pragma_index_list(?) WHERE origin=? AND partial=0 AND \"unique\"=1 ORDER BY seq",
    )?;
    let names: Vec<String> = statement
        .query_map(params![TABLE, origin], |row| row.get(0))?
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
