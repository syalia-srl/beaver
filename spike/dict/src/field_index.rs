use crate::{Error, Result};
use rusqlite::{Connection, OptionalExtension, params, types::Value as SqlValue};
use serde_json::Value;
use std::collections::BTreeMap;

pub(crate) const TABLE: &str = "__beaver_field_index__";
pub(crate) const MANIFEST: &str = "__beaver_field_index_manifest__";
/// One row per projected item, so a reader can prove the index covers every
/// row in the owner table. A resource name is never a JSON path: `\0` cannot
/// appear in a JSON key produced by a host.
pub(crate) const ROW_MARKER: &str = "\0row";

#[derive(Debug, Clone, PartialEq)]
pub struct FieldIndex {
    pub field: String,
    pub declared: bool,
    pub complete: bool,
    pub rows: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueryPlan {
    pub indexed: Vec<String>,
    pub scanned: Vec<String>,
    pub estimated_rows: u64,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Operator {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
}

impl Operator {
    pub fn parse(operator: &str) -> Result<Self> {
        match operator {
            "==" => Ok(Self::Eq),
            "!=" => Ok(Self::Ne),
            ">" => Ok(Self::Gt),
            ">=" => Ok(Self::Ge),
            "<" => Ok(Self::Lt),
            "<=" => Ok(Self::Le),
            _ => Err(Error::Invalid(format!(
                "filter operator must be one of ==, !=, >, >=, <, <=, got {operator:?}"
            ))),
        }
    }

    pub fn sql(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Ne => "!=",
            Self::Gt => ">",
            Self::Ge => ">=",
            Self::Lt => "<",
            Self::Le => "<=",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Filter {
    pub path: String,
    pub operator: Operator,
    pub value: Value,
}

pub(crate) fn initialize(c: &Connection, write: bool) -> Result<bool> {
    if !table(c, TABLE, write, |_| {
        c.execute_batch(
            "CREATE TABLE __beaver_field_index__ (
                 kind      TEXT NOT NULL,
                 name      TEXT NOT NULL,
                 item_key  TEXT NOT NULL,
                 field     TEXT NOT NULL,
                 value     TEXT,
                 value_num REAL,
                 PRIMARY KEY (kind, name, item_key, field)
             )",
        )
    })? {
        return Ok(false);
    }
    let columns: bool = c.query_row(
        "SELECT count(*)=6 AND count(CASE WHEN hidden=0
            AND ((cid=0 AND name='kind' AND upper(type)='TEXT' AND \"notnull\"=1 AND pk=1)
              OR (cid=1 AND name='name' AND upper(type)='TEXT' AND \"notnull\"=1 AND pk=2)
              OR (cid=2 AND name='item_key' AND upper(type)='TEXT' AND \"notnull\"=1 AND pk=3)
              OR (cid=3 AND name='field' AND upper(type)='TEXT' AND \"notnull\"=1 AND pk=4)
              OR (cid=4 AND name='value' AND upper(type)='TEXT' AND \"notnull\"=0 AND pk=0)
              OR (cid=5 AND name='value_num' AND upper(type)='REAL' AND \"notnull\"=0 AND pk=0))
            THEN 1 END)=6
         FROM pragma_table_xinfo('__beaver_field_index__')",
        [],
        |row| row.get(0),
    )?;
    if !columns {
        return Err(incompatible("field index has unexpected columns"));
    }
    for (name, definition) in [
        (
            "idx_field_lookup",
            "CREATE INDEX idx_field_lookup ON __beaver_field_index__ (kind, name, field, value)",
        ),
        (
            "idx_field_lookup_num",
            "CREATE INDEX idx_field_lookup_num ON __beaver_field_index__ (kind, name, field, value_num)",
        ),
    ] {
        if !index(c, name, write, definition)? {
            return Ok(false);
        }
    }
    let primary = key_index(c, TABLE, true)?;
    if !same_columns(&primary, &["kind", "name", "item_key", "field"]) {
        return Err(incompatible("field index primary key changed"));
    }
    if !same_columns(
        &key_columns(c, "idx_field_lookup")?,
        &["kind", "name", "field", "value"],
    ) {
        return Err(incompatible("field index text lookup changed"));
    }
    if !same_columns(
        &key_columns(c, "idx_field_lookup_num")?,
        &["kind", "name", "field", "value_num"],
    ) {
        return Err(incompatible("field index numeric lookup changed"));
    }

    if !table(c, MANIFEST, write, |_| {
        c.execute_batch(
            "CREATE TABLE __beaver_field_index_manifest__ (
                 kind     TEXT NOT NULL,
                 name     TEXT NOT NULL,
                 field    TEXT NOT NULL,
                 complete INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (kind, name, field)
             )",
        )
    })? {
        return Ok(false);
    }
    let columns: bool = c.query_row(
        "SELECT count(*)=4 AND count(CASE WHEN hidden=0
            AND ((cid=0 AND name='kind' AND upper(type)='TEXT' AND \"notnull\"=1 AND pk=1)
              OR (cid=1 AND name='name' AND upper(type)='TEXT' AND \"notnull\"=1 AND pk=2)
              OR (cid=2 AND name='field' AND upper(type)='TEXT' AND \"notnull\"=1 AND pk=3)
              OR (cid=3 AND name='complete' AND upper(type)='INTEGER' AND \"notnull\"=1 AND pk=0))
            THEN 1 END)=4
         FROM pragma_table_xinfo('__beaver_field_index_manifest__')",
        [],
        |row| row.get(0),
    )?;
    if !columns {
        return Err(incompatible("field index manifest has unexpected columns"));
    }
    let primary = key_index(c, MANIFEST, true)?;
    if !same_columns(&primary, &["kind", "name", "field"]) {
        return Err(incompatible("field index manifest primary key changed"));
    }
    Ok(true)
}

fn incompatible(reason: &str) -> Error {
    Error::UnsupportedSchema(format!("field index: {reason}"))
}

fn object_kind(c: &Connection, name: &str) -> Result<Option<String>> {
    Ok(c.query_row(
        "SELECT type FROM sqlite_schema WHERE name=? COLLATE NOCASE",
        [name],
        |row| row.get(0),
    )
    .optional()?)
}

fn table(
    c: &Connection,
    name: &str,
    write: bool,
    create: impl FnOnce(&Connection) -> rusqlite::Result<()>,
) -> Result<bool> {
    match object_kind(c, name)?.as_deref() {
        Some("table") => Ok(true),
        Some(_) => Err(incompatible(&format!("{name} is not a table"))),
        None if !write => Ok(false),
        None => {
            create(c)?;
            Ok(true)
        }
    }
}

fn index(c: &Connection, name: &str, write: bool, create: &str) -> Result<bool> {
    match object_kind(c, name)?.as_deref() {
        Some("index") => Ok(true),
        Some(_) => Err(incompatible(&format!("{name} is not an index"))),
        None if !write => Ok(false),
        None => {
            c.execute_batch(create)?;
            Ok(true)
        }
    }
}

fn key_index(c: &Connection, table: &str, primary: bool) -> Result<Vec<String>> {
    let mut statement = c.prepare(
        "SELECT name FROM pragma_index_list(?)
         WHERE origin=? AND partial=0 AND \"unique\"=1 ORDER BY seq",
    )?;
    let origin = if primary { "pk" } else { "c" };
    let names: Vec<String> = statement
        .query_map(params![table, origin], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    match names.as_slice() {
        [name] => key_columns(c, name),
        [] => Ok(Vec::new()),
        _ => Err(incompatible(&format!("{table} has several key indexes"))),
    }
}

fn key_columns(c: &Connection, index: &str) -> Result<Vec<String>> {
    let mut statement = c.prepare("SELECT name FROM pragma_index_info(?) ORDER BY seqno")?;
    let columns: Vec<String> = statement
        .query_map([index], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(columns)
}

fn same_columns(actual: &[String], expected: &[&str]) -> bool {
    actual.len() == expected.len()
        && actual
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual == expected)
}

pub(crate) fn declare(c: &Connection, kind: &str, name: &str, fields: &[String]) -> Result<()> {
    let mut statement = c.prepare_cached(&format!(
        "INSERT OR IGNORE INTO {MANIFEST} (kind, name, field, complete) VALUES (?, ?, ?, 0)"
    ))?;
    for field in fields {
        statement.execute(params![kind, name, field])?;
    }
    Ok(())
}

pub(crate) fn manifest(c: &Connection, kind: &str, name: &str) -> Result<BTreeMap<String, bool>> {
    let mut statement = c.prepare_cached(&format!(
        "SELECT field, complete FROM {MANIFEST} WHERE kind=? AND name=? ORDER BY field"
    ))?;
    let rows = statement.query_map(params![kind, name], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0))
    })?;
    let mut result = BTreeMap::new();
    for row in rows {
        let (field, complete) = row?;
        result.insert(field, complete);
    }
    Ok(result)
}

pub(crate) fn declared_fields(c: &Connection, kind: &str, name: &str) -> Result<Vec<String>> {
    Ok(manifest(c, kind, name)?.into_keys().collect())
}

pub(crate) fn mark_complete(
    c: &Connection,
    kind: &str,
    name: &str,
    fields: &[String],
) -> Result<()> {
    let mut statement = c.prepare_cached(&format!(
        "UPDATE {MANIFEST} SET complete=1 WHERE kind=? AND name=? AND field=?"
    ))?;
    for field in fields {
        statement.execute(params![kind, name, field])?;
    }
    Ok(())
}

pub(crate) fn downgrade(c: &Connection, kind: &str, name: &str) -> Result<()> {
    c.prepare_cached(&format!(
        "UPDATE {MANIFEST} SET complete=0 WHERE kind=? AND name=?"
    ))?
    .execute(params![kind, name])?;
    Ok(())
}

/// Clear the completeness flag of the named fields, leaving the others alone.
pub(crate) fn downgrade_fields(
    c: &Connection,
    kind: &str,
    name: &str,
    fields: &[String],
) -> Result<()> {
    let mut statement = c.prepare_cached(&format!(
        "UPDATE {MANIFEST} SET complete=0 WHERE kind=? AND name=? AND field=?"
    ))?;
    for field in fields {
        statement.execute(params![kind, name, field])?;
    }
    Ok(())
}

fn extract<'a>(item: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = item;
    for part in path.split('.') {
        current = match current {
            Value::Object(object) => object.get(part)?,
            _ => return None,
        };
    }
    Some(current)
}

fn normalize(value: &Value) -> Result<(Option<String>, Option<f64>)> {
    match value {
        Value::Null => Ok((None, None)),
        Value::Bool(value) => Ok((
            Some(if *value { "True" } else { "False" }.into()),
            Some(if *value { 1.0 } else { 0.0 }),
        )),
        Value::Number(number) => {
            let numeric = number
                .as_f64()
                .ok_or_else(|| Error::Invalid("indexed number is outside the f64 range".into()))?;
            if !numeric.is_finite() {
                return Err(Error::Invalid("indexed number must be finite".into()));
            }
            let text = if let Some(value) = number.as_i64() {
                value.to_string()
            } else if let Some(value) = number.as_u64() {
                value.to_string()
            } else {
                number.to_string()
            };
            Ok((Some(text), Some(numeric)))
        }
        Value::String(value) => Ok((Some(value.clone()), None)),
        Value::Array(_) | Value::Object(_) => Err(Error::Invalid(format!(
            "cannot index a value of type {}; only str, int, float, bool and None are indexable",
            match value {
                Value::Array(_) => "array",
                Value::Object(_) => "object",
                _ => "unknown",
            }
        ))),
    }
}

pub(crate) fn build_rows(
    kind: &str,
    name: &str,
    item_key: &str,
    item: &Value,
    fields: &[String],
) -> Result<Vec<(String, String, String, String, Option<String>, Option<f64>)>> {
    let mut rows = Vec::with_capacity(fields.len());
    for field in fields {
        let Some(raw) = extract(item, field) else {
            continue;
        };
        let (value, value_num) = normalize(raw)?;
        rows.push((
            kind.to_owned(),
            name.to_owned(),
            item_key.to_owned(),
            field.clone(),
            value,
            value_num,
        ));
    }
    Ok(rows)
}

pub(crate) fn index_item(
    c: &Connection,
    kind: &str,
    name: &str,
    item_key: &str,
    item: &Value,
    fields: &[String],
) -> Result<()> {
    unindex_item(c, kind, name, item_key)?;
    project_item(c, kind, name, item_key, item, fields)?;
    insert_marker(c, kind, name, item_key)
}

/// Insert this item's projections for `fields`, leaving every other field and
/// the item's coverage marker untouched. A subset rebuild clears the target
/// fields once, then projects each item with this.
pub(crate) fn project_item(
    c: &Connection,
    kind: &str,
    name: &str,
    item_key: &str,
    item: &Value,
    fields: &[String],
) -> Result<()> {
    let rows = build_rows(kind, name, item_key, item, fields)?;
    let mut statement = c.prepare_cached(&format!(
        "INSERT INTO {TABLE} (kind, name, item_key, field, value, value_num) VALUES (?, ?, ?, ?, ?, ?)"
    ))?;
    for (kind, name, item_key, field, value, value_num) in rows {
        statement.execute(params![kind, name, item_key, field, value, value_num])?;
    }
    Ok(())
}

/// Record that one item was projected by this engine. A full rebuild clears the
/// markers first and recreates them as it visits every row.
pub(crate) fn insert_marker(c: &Connection, kind: &str, name: &str, item_key: &str) -> Result<()> {
    c.prepare_cached(&format!(
        "INSERT INTO {TABLE} (kind, name, item_key, field, value, value_num)
         VALUES (?, ?, ?, ?, NULL, NULL)"
    ))?
    .execute(params![kind, name, item_key, ROW_MARKER])?;
    Ok(())
}

/// How many items this index has projected. A reader compares it with the
/// owner table's row count: equality means no writer bypassed the index.
pub(crate) fn indexed_items(c: &Connection, kind: &str, name: &str) -> Result<u64> {
    Ok(c.query_row(
        &format!("SELECT count(*) FROM {TABLE} WHERE kind=? AND name=? AND field=?"),
        params![kind, name, ROW_MARKER],
        |row| row.get::<_, i64>(0),
    )? as u64)
}

pub(crate) fn unindex_item(c: &Connection, kind: &str, name: &str, item_key: &str) -> Result<()> {
    c.prepare_cached(&format!(
        "DELETE FROM {TABLE} WHERE kind=? AND name=? AND item_key=?"
    ))?
    .execute(params![kind, name, item_key])?;
    Ok(())
}

pub(crate) fn clear_index(c: &Connection, kind: &str, name: &str) -> Result<()> {
    c.prepare_cached(&format!("DELETE FROM {TABLE} WHERE kind=? AND name=?"))?
        .execute(params![kind, name])?;
    Ok(())
}

/// Delete one field's projections, including keys written by the released
/// Python writer (`1.0` where this engine writes `1`). Other fields and the
/// coverage markers are untouched, so a subset rebuild can replace a single
/// field without weakening the rest of the index.
pub(crate) fn clear_fields(c: &Connection, kind: &str, name: &str, fields: &[String]) -> Result<()> {
    let mut statement = c.prepare_cached(&format!(
        "DELETE FROM {TABLE} WHERE kind=? AND name=? AND field=?"
    ))?;
    for field in fields {
        statement.execute(params![kind, name, field])?;
    }
    Ok(())
}

/// Delete the per-item coverage markers, which the next full rebuild recreates
/// as it projects every row.
pub(crate) fn clear_markers(c: &Connection, kind: &str, name: &str) -> Result<()> {
    c.prepare_cached(&format!(
        "DELETE FROM {TABLE} WHERE kind=? AND name=? AND field=?"
    ))?
    .execute(params![kind, name, ROW_MARKER])?;
    Ok(())
}

pub(crate) fn field_indexes(c: &Connection, kind: &str, name: &str) -> Result<Vec<FieldIndex>> {
    let declared = manifest(c, kind, name)?;
    let mut statement = c.prepare_cached(&format!(
        "SELECT field, count(*) FROM {TABLE} WHERE kind=? AND name=? GROUP BY field"
    ))?;
    let counts: BTreeMap<String, u64> = statement
        .query_map(params![kind, name], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(declared
        .into_iter()
        .map(|(field, complete)| FieldIndex {
            rows: counts.get(&field).copied().unwrap_or(0),
            field,
            declared: true,
            complete,
        })
        .collect())
}

fn sql_value(value: &Value) -> Result<SqlValue> {
    match value {
        Value::Null => Ok(SqlValue::Null),
        Value::Bool(value) => Ok(SqlValue::Integer(i64::from(*value))),
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                Ok(SqlValue::Integer(value))
            } else if let Some(value) = number.as_u64() {
                i64::try_from(value)
                    .map(SqlValue::Integer)
                    .map_err(|_| Error::Invalid("filter integer is too large".into()))
            } else {
                let value = number.as_f64().ok_or_else(|| {
                    Error::Invalid("filter number is outside the f64 range".into())
                })?;
                if !value.is_finite() {
                    return Err(Error::Invalid("filter number must be finite".into()));
                }
                Ok(SqlValue::Real(value))
            }
        }
        Value::String(value) => Ok(SqlValue::Text(value.clone())),
        Value::Array(_) | Value::Object(_) => {
            Err(Error::Invalid("filter values must be JSON scalars".into()))
        }
    }
}

fn numeric(value: &Value) -> Result<f64> {
    match value {
        Value::Bool(value) => Ok(if *value { 1.0 } else { 0.0 }),
        Value::Number(number) => {
            let value = number
                .as_f64()
                .ok_or_else(|| Error::Invalid("filter number is outside the f64 range".into()))?;
            if !value.is_finite() {
                return Err(Error::Invalid("filter number must be finite".into()));
            }
            Ok(value)
        }
        _ => Err(Error::Invalid(
            "numeric index predicates require a number or boolean".into(),
        )),
    }
}

fn scan_clause(alias: &str, column: &str, filter: &Filter) -> Result<(String, Vec<SqlValue>)> {
    Ok((
        format!(
            "json_extract({alias}.{column}, ?) {} ?",
            filter.operator.sql()
        ),
        vec![
            SqlValue::Text(format!("$.{}", filter.path)),
            sql_value(&filter.value)?,
        ],
    ))
}

fn index_clause(
    kind: &str,
    name: &str,
    key_expr: &str,
    filter: &Filter,
) -> Result<(String, Vec<SqlValue>)> {
    let operator = filter.operator;
    let (predicate, value) = match &filter.value {
        Value::Null => ("0".to_owned(), SqlValue::Null),
        Value::String(value) => {
            let text = SqlValue::Text(value.clone());
            let predicate = match operator {
                Operator::Eq => "value_num IS NULL AND value IS NOT NULL AND value = ?",
                Operator::Ne => "(value_num IS NOT NULL OR (value IS NOT NULL AND value != ?))",
                Operator::Gt => "value_num IS NULL AND value IS NOT NULL AND value > ?",
                Operator::Ge => "value_num IS NULL AND value IS NOT NULL AND value >= ?",
                Operator::Lt => "(value_num IS NOT NULL OR (value IS NOT NULL AND value < ?))",
                Operator::Le => "(value_num IS NOT NULL OR (value IS NOT NULL AND value <= ?))",
            };
            (predicate.to_owned(), text)
        }
        Value::Bool(_) | Value::Number(_) => {
            let number = SqlValue::Real(numeric(&filter.value)?);
            let predicate = match operator {
                Operator::Eq => "value_num = ?",
                Operator::Ne => {
                    "((value_num IS NOT NULL AND value_num != ?) OR (value_num IS NULL AND value IS NOT NULL))"
                }
                Operator::Gt => "(value_num > ? OR (value_num IS NULL AND value IS NOT NULL))",
                Operator::Ge => "(value_num >= ? OR (value_num IS NULL AND value IS NOT NULL))",
                Operator::Lt => "value_num < ?",
                Operator::Le => "value_num <= ?",
            };
            (predicate.to_owned(), number)
        }
        Value::Array(_) | Value::Object(_) => {
            return Err(Error::Invalid("filter values must be JSON scalars".into()));
        }
    };
    if predicate == "0" {
        return Ok(("0".to_owned(), Vec::new()));
    }
    Ok((
        format!(
            "{key_expr} IN (SELECT CAST(item_key AS REAL) FROM {TABLE} \
             WHERE kind=? AND name=? AND field=? AND {predicate})"
        ),
        vec![
            SqlValue::Text(kind.to_owned()),
            SqlValue::Text(name.to_owned()),
            SqlValue::Text(filter.path.clone()),
            value,
        ],
    ))
}

pub(crate) fn plan_filters(
    kind: &str,
    name: &str,
    filters: &[Filter],
    complete: &BTreeMap<String, bool>,
    key_expr: &str,
    column: &str,
    alias: &str,
) -> Result<(Vec<String>, Vec<SqlValue>, Vec<String>, Vec<String>)> {
    let mut clauses = Vec::with_capacity(filters.len());
    let mut parameters = Vec::new();
    let mut indexed = Vec::new();
    let mut scanned = Vec::new();
    for filter in filters {
        if complete.get(&filter.path) == Some(&true) {
            let (clause, params) = index_clause(kind, name, key_expr, filter)?;
            indexed.push(filter.path.clone());
            clauses.push(clause);
            parameters.extend(params);
        } else {
            let (clause, params) = scan_clause(alias, column, filter)?;
            scanned.push(filter.path.clone());
            clauses.push(clause);
            parameters.extend(params);
        }
    }
    Ok((clauses, parameters, indexed, scanned))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "field_index_coverage_tests.rs"]
mod coverage_tests;
