use crate::field_index::Filter;
use crate::log::Order;
use crate::{
    Database, Error, Format, LoadStrategy, Result, Session, check_cancel,
    events::{self, AutoEvent},
    operation::Owner,
    work,
};
use rusqlite::{Connection, OptionalExtension, params, types::Value as SqlValue};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    io::{BufRead, Write},
    sync::atomic::AtomicBool,
};

#[derive(Clone)]
pub struct Docs {
    owner: Owner,
    name: String,
}

/// One stored document: the id and the raw JSON text of its body. The host
/// parses the text, so a hand-written row that is not JSON fails at the client
/// that reads it instead of being silently dropped.
#[derive(Debug, Clone, PartialEq)]
pub struct Doc {
    pub id: String,
    pub body: String,
}

/// One search result. The score is `NULL` for a plain scan, the best FTS rank
/// for a full-text query, and the matching trigram count for a fuzzy query.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoredDoc {
    pub id: String,
    pub body: String,
    pub score: Option<f64>,
}

/// A document query, compiled to the same SQL as the released client.
#[derive(Debug, Clone, Default)]
pub struct DocQuery {
    pub fts: Option<String>,
    pub on: Vec<String>,
    pub fuzzy: Option<String>,
    pub filters: Vec<Filter>,
    pub sort: Vec<(String, Order)>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
}

impl Database {
    pub fn docs(&self, name: &str) -> Result<Docs> {
        Docs::new(Owner::Database(self.clone()), name)
    }
}

impl Session {
    pub fn docs(&self, name: &str) -> Result<Docs> {
        Docs::new(Owner::Session(self.borrowed()), name)
    }
}

impl Docs {
    fn new(owner: Owner, name: &str) -> Result<Self> {
        if name.is_empty() {
            return Err(Error::Invalid(
                "document collection name must be nonempty".into(),
            ));
        }
        Ok(Self {
            owner,
            name: name.into(),
        })
    }

    async fn operate<T: Send + 'static>(
        &self,
        write: bool,
        operation: impl FnOnce(&Connection, &str, &AtomicBool) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let name = self.name.clone();
        self.owner
            .operate(write, move |c, flag| operation(c, &name, flag))
            .await
    }

    async fn operate_notify<T: Send + 'static>(
        &self,
        notices: Vec<AutoEvent>,
        operation: impl FnOnce(&Connection, &str, &AtomicBool) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let name = self.name.clone();
        self.owner
            .operate_notify(notices, move |c, flag| operation(c, &name, flag))
            .await
    }

    fn topic(&self) -> events::Topic {
        events::topic(&self.owner.database(), "documents", &self.name)
    }

    /// Store or replace one document and rebuild its index rows. The body must
    /// be one JSON value; the text is stored verbatim, as the host wrote it.
    pub async fn index_raw(&self, id: String, body: String, fts: bool, fuzzy: bool) -> Result<()> {
        let notices = self.topic().event("index", || Some(json!({}))).into_iter().collect();
        self.operate_notify(notices, move |c, name, _| {
            insert_document(c, name, &id, &body, fts, fuzzy)
        })
        .await
    }

    /// Apply a whole batch inside one transaction, in input order. Each item
    /// carries its own full-text and fuzzy flags, as the released batch does.
    pub async fn index_many_raw(&self, items: Vec<(String, String, bool, bool)>) -> Result<()> {
        self.operate(true, move |c, name, flag| {
            for (id, body, fts, fuzzy) in items {
                check_cancel(flag)?;
                insert_document(c, name, &id, &body, fts, fuzzy)?;
            }
            Ok(())
        })
        .await
    }

    pub async fn get_raw(&self, id: &str) -> Result<Doc> {
        let wanted = id.to_owned();
        self.operate(false, move |c, name, _| {
            c.query_row(
                "SELECT data FROM __beaver_documents__
                 WHERE collection COLLATE BINARY=? AND item_id COLLATE BINARY=?",
                params![name, wanted],
                |row| {
                    Ok(Doc {
                        id: wanted.clone(),
                        body: row.get(0)?,
                    })
                },
            )
            .optional()?
            .ok_or(Error::Missing(wanted))
        })
        .await
    }

    /// Return the documents that exist, in id order. Missing ids are skipped,
    /// as the released client does.
    pub async fn get_many_raw(&self, ids: Vec<String>) -> Result<Vec<Doc>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.operate(false, move |c, name, flag| {
            let placeholders = vec!["?"; ids.len()].join(",");
            let sql = format!(
                "SELECT item_id, data FROM __beaver_documents__
                 WHERE collection COLLATE BINARY=? AND item_id IN ({placeholders})
                 ORDER BY item_id"
            );
            let mut statement = c.prepare_cached(&sql)?;
            let mut parameters: Vec<SqlValue> = Vec::with_capacity(ids.len() + 1);
            parameters.push(SqlValue::Text(name.to_owned()));
            parameters.extend(ids.into_iter().map(SqlValue::Text));
            let mut rows = statement.query(rusqlite::params_from_iter(parameters))?;
            let mut docs = Vec::new();
            while let Some(row) = rows.next()? {
                check_cancel(flag)?;
                docs.push(Doc {
                    id: row.get(0)?,
                    body: row.get(1)?,
                });
            }
            Ok(docs)
        })
        .await
    }

    /// Remove one document and both of its index entries. Dropping a missing id
    /// is not an error, matching the released client.
    pub async fn drop(&self, id: &str) -> Result<()> {
        self.drop_with_target(id, id).await
    }

    /// The same drop with the 2.5 event's `target` text. The released payload
    /// was `str(id_or_document)`, so a Python caller that passed a `Document`
    /// carries its repr; a Rust caller passing an id gets the id.
    pub(crate) async fn drop_with_target(&self, id: &str, target: &str) -> Result<()> {
        let wanted = id.to_owned();
        let notices = self
            .topic()
            .event("drop", || Some(json!({"target": target})))
            .into_iter()
            .collect();
        self.operate_notify(notices, move |c, name, _| {
            c.execute(
                "DELETE FROM __beaver_documents__
                 WHERE collection COLLATE BINARY=? AND item_id COLLATE BINARY=?",
                params![name, wanted],
            )?;
            delete_fts_rows(c, name, std::slice::from_ref(&wanted))?;
            c.execute(TRIGRAM_DELETE, params![name, wanted])?;
            Ok(())
        })
        .await
    }

    pub async fn query_raw(&self, query: DocQuery) -> Result<Vec<ScoredDoc>> {
        self.operate(false, move |c, name, flag| {
            let Some((sql, parameters)) = compile(name, &query)? else {
                return Ok(Vec::new());
            };
            let mut statement = c.prepare_cached(&sql).map_err(fts_error)?;
            let mut rows = statement
                .query(rusqlite::params_from_iter(parameters))
                .map_err(fts_error)?;
            let mut results = Vec::new();
            while let Some(row) = rows.next().map_err(fts_error)? {
                check_cancel(flag)?;
                results.push(ScoredDoc {
                    id: row.get(0)?,
                    body: row.get(1)?,
                    score: row.get(2)?,
                });
            }
            Ok(results)
        })
        .await
    }

    pub async fn count(&self) -> Result<u64> {
        self.operate(false, |c, name, _| count(c, name)).await
    }

    pub async fn clear(&self) -> Result<()> {
        self.operate(true, |c, name, _| clear(c, name)).await
    }

    /// Capture every document in id order, the order the released client's
    /// primary-key scan yields, before yielding control.
    pub async fn snapshot_raw(&self) -> Result<Vec<Doc>> {
        self.operate(false, |c, name, flag| {
            let mut statement = c.prepare_cached(SNAPSHOT)?;
            let mut rows = statement.query([name])?;
            let mut docs = Vec::new();
            while let Some(row) = rows.next()? {
                check_cancel(flag)?;
                docs.push(Doc {
                    id: row.get(0)?,
                    body: row.get(1)?,
                });
            }
            Ok(docs)
        })
        .await
    }

    /// Write the released JSON envelope or one `{id, body}` per JSONL line.
    pub async fn dump<W: Write + Send + 'static>(
        &self,
        format: Format,
        mut output: W,
    ) -> Result<W> {
        self.operate(false, move |c, name, flag| {
            if format == Format::Json {
                output.write_all(b"{\"metadata\":")?;
                serde_json::to_writer(
                    &mut output,
                    &json!({"type": "Documents", "name": name, "count": count(c, name)?}),
                )
                .map_err(sink_error)?;
                output.write_all(b",\"items\":[")?;
            }
            let mut first = true;
            let mut statement = c.prepare_cached(SNAPSHOT)?;
            let mut rows = statement.query([name])?;
            while let Some(row) = rows.next()? {
                check_cancel(flag)?;
                let id: String = row.get(0)?;
                let body: String = row.get(1)?;
                if format == Format::Json && !first {
                    output.write_all(b",")?;
                }
                first = false;
                serde_json::to_writer(&mut output, &json!({"id": id, "body": parse(&body)?}))
                    .map_err(sink_error)?;
                if format == Format::JsonLines {
                    output.write_all(b"\n")?;
                }
            }
            if format == Format::Json {
                output.write_all(b"]}")?;
            }
            output.flush()?;
            Ok(output)
        })
        .await
    }

    /// Parse the whole document before opening a writer, then apply it in one
    /// transaction. Load reindexes full text only, as the released client does:
    /// a dump carries documents, not their trigram rows.
    pub async fn load<R: BufRead + Send + 'static>(
        &self,
        format: Format,
        strategy: LoadStrategy,
        input: R,
    ) -> Result<()> {
        let cancellation = crate::Cancellation::new();
        let flag = cancellation.flag();
        let items = work(move || {
            let mut items = Vec::new();
            read_items(format, input, &flag, |item| {
                items.push(item);
                Ok(())
            })?;
            Ok(items)
        })
        .await?;
        self.load_raw(strategy, items).await
    }

    /// Apply host-decoded `(id, body)` pairs atomically. Body text must be one
    /// JSON value and is stored verbatim. 2.5 reached the decorated `index`
    /// per item; its `clear` carried no event, so an overwrite publishes only
    /// the per-item `index` rows.
    pub async fn load_raw(
        &self,
        strategy: LoadStrategy,
        items: Vec<(String, String)>,
    ) -> Result<()> {
        let topic = self.topic();
        let notices = if topic.active() {
            (0..items.len())
                .filter_map(|_| topic.event("index", || Some(json!({}))))
                .collect()
        } else {
            Vec::new()
        };
        self.operate_notify(notices, move |c, name, flag| {
            if strategy == LoadStrategy::Overwrite {
                clear(c, name)?;
            }
            for (id, body) in items {
                check_cancel(flag)?;
                insert_document(c, name, &id, &body, true, false)?;
            }
            Ok(())
        })
        .await
    }
}

const SNAPSHOT: &str = "SELECT item_id, data FROM __beaver_documents__
                        WHERE collection COLLATE BINARY=? ORDER BY item_id";
const DOCUMENT_INSERT: &str = "INSERT OR REPLACE INTO __beaver_documents__(
    collection, item_id, data) VALUES (?, ?, ?)";
const FTS_INSERT: &str = "INSERT INTO __beaver_fts_index__(
    collection, item_id, field_path, field_content) VALUES (?, ?, ?, ?)";
const FTS_DELETE_MATCH: &str = "DELETE FROM __beaver_fts_index__
    WHERE __beaver_fts_index__ MATCH ? AND collection = ? AND item_id = ?";
const FTS_DELETE_SCAN: &str =
    "DELETE FROM __beaver_fts_index__ WHERE collection = ? AND item_id = ?";
const TRIGRAM_DELETE: &str = "DELETE FROM __beaver_trigrams__
    WHERE collection COLLATE BINARY=? AND item_id COLLATE BINARY=?";
const TRIGRAM_INSERT: &str = "INSERT OR IGNORE INTO __beaver_trigrams__(
    collection, item_id, trigram) VALUES (?, ?, ?)";

fn insert_document(
    c: &Connection,
    name: &str,
    id: &str,
    body: &str,
    fts: bool,
    fuzzy: bool,
) -> Result<()> {
    let value = parse(body)?;
    if c.prepare_cached(DOCUMENT_INSERT)?
        .execute(params![name, id, body])?
        != 1
    {
        return Err(Error::Invalid("document was not stored".into()));
    }

    delete_fts_rows(c, name, &[id.to_owned()])?;
    let mut flat = Vec::new();
    flatten(&value, "", &mut flat);
    let indexed = flat
        .into_iter()
        .filter(|(_, content)| !content.trim().is_empty())
        .collect::<Vec<_>>();
    if fts && !indexed.is_empty() {
        let mut statement = c.prepare_cached(FTS_INSERT)?;
        for (path, content) in &indexed {
            statement.execute(params![name, id, path, content])?;
        }
    }

    c.execute(TRIGRAM_DELETE, params![name, id])?;
    if fuzzy {
        let full = indexed
            .iter()
            .map(|(_, content)| content.as_str())
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let trigrams = trigrams(&full);
        if !trigrams.is_empty() {
            let mut statement = c.prepare_cached(TRIGRAM_INSERT)?;
            for trigram in trigrams {
                statement.execute(params![name, id, trigram])?;
            }
        }
    }
    Ok(())
}

fn delete_fts_rows(c: &Connection, name: &str, ids: &[String]) -> Result<()> {
    let mut matched = c.prepare_cached(FTS_DELETE_MATCH)?;
    let mut scanned = c.prepare_cached(FTS_DELETE_SCAN)?;
    for id in ids {
        match fts_id_filter(id) {
            Some(query) => {
                matched.execute(params![query, name, id])?;
            }
            None => {
                scanned.execute(params![name, id])?;
            }
        }
    }
    Ok(())
}

/// The FTS5 query that finds an id's rows, or None when the id has no tokens.
/// FTS5 cannot use an index for `item_id = ?`, so MATCH finds the candidates and
/// the equality drops other ids that tokenize alike.
fn fts_id_filter(id: &str) -> Option<String> {
    if !id.chars().any(char::is_alphanumeric) {
        return None;
    }
    Some(format!("item_id:\"{}\"", id.replace('"', "\"\"")))
}

fn flatten(value: &Value, parent: &str, out: &mut Vec<(String, String)>) {
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                let path = if parent.is_empty() {
                    key.clone()
                } else {
                    format!("{parent}.{key}")
                };
                flatten(item, &path, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::Object(_) | Value::Array(_) => flatten(item, parent, out),
                    Value::String(text) => out.push((parent.to_owned(), text.clone())),
                    _ => {}
                }
            }
        }
        Value::String(text) => out.push((parent.to_owned(), text.clone())),
        _ => {}
    }
}

fn trigrams(text: &str) -> BTreeSet<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < 3 {
        return BTreeSet::new();
    }
    chars.windows(3).map(|w| w.iter().collect()).collect()
}

/// Compile the query to the released SQL. `None` means the fuzzy query is too
/// short to have trigrams, which the released client answers with no rows
/// before it reaches SQL.
fn compile(name: &str, query: &DocQuery) -> Result<Option<(String, Vec<SqlValue>)>> {
    let fts = query.fts.as_deref().filter(|text| !text.is_empty());
    let fuzzy = query.fuzzy.as_deref().filter(|text| !text.is_empty());
    let fuzzy_trigrams = match fuzzy {
        Some(text) => trigram_list(text),
        None => Vec::new(),
    };
    if fuzzy.is_some() && fuzzy_trigrams.is_empty() {
        return Ok(None);
    }

    let mut parts = vec!["SELECT d.item_id, d.data".to_owned()];
    let mut parameters = Vec::new();
    if fts.is_some() {
        parts.push(", MIN(f.rank) as score".into());
    } else if fuzzy.is_some() {
        parts.push(", count_matches as score".into());
    } else {
        parts.push(", NULL as score".into());
    }
    parts.push("FROM __beaver_documents__ d".into());

    if fts.is_some() {
        parts.push(
            "JOIN __beaver_fts_index__ f
             ON d.collection = f.collection AND d.item_id = f.item_id"
                .into(),
        );
    }
    if fuzzy.is_some() {
        let placeholders = vec!["?"; fuzzy_trigrams.len()].join(",");
        parts.push(format!(
            "JOIN (
                 SELECT item_id, COUNT(*) as count_matches
                 FROM __beaver_trigrams__
                 WHERE collection = ? AND trigram IN ({placeholders})
                 GROUP BY item_id
             ) t ON d.item_id = t.item_id"
        ));
        parameters.push(SqlValue::Text(name.to_owned()));
        parameters.extend(fuzzy_trigrams.into_iter().map(SqlValue::Text));
    }

    let mut where_clauses = vec!["d.collection = ?".to_owned()];
    parameters.push(SqlValue::Text(name.to_owned()));
    if let Some(text) = fts {
        where_clauses.push("__beaver_fts_index__ MATCH ?".into());
        parameters.push(SqlValue::Text(text.to_owned()));
        if !query.on.is_empty() {
            let placeholders = vec!["?"; query.on.len()].join(",");
            where_clauses.push(format!("f.field_path IN ({placeholders})"));
            parameters.extend(query.on.iter().cloned().map(SqlValue::Text));
        }
    }
    for filter in &query.filters {
        where_clauses.push(format!(
            "json_extract(d.data, ?) {} ?",
            filter.operator.sql()
        ));
        parameters.push(SqlValue::Text(format!("$.{}", filter.path)));
        parameters.push(sql_value(&filter.value)?);
    }
    parts.push(format!("WHERE {}", where_clauses.join(" AND ")));

    if fts.is_some() {
        parts.push("GROUP BY d.item_id".into());
        parts.push("ORDER BY score".into());
    } else if fuzzy.is_some() {
        parts.push("ORDER BY score DESC".into());
    } else if query.sort.is_empty() {
        parts.push("ORDER BY d.item_id".into());
    } else {
        let order = query
            .sort
            .iter()
            .map(|(_, order)| {
                format!(
                    "json_extract(d.data, ?) {}",
                    match order {
                        Order::Asc => "ASC",
                        Order::Desc => "DESC",
                    }
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        for (field, _) in &query.sort {
            parameters.push(SqlValue::Text(format!("$.{field}")));
        }
        parts.push(format!("ORDER BY {order}"));
    }

    if let Some(limit) = query.limit {
        parts.push("LIMIT ?".into());
        parameters.push(SqlValue::Integer(bound(limit, "limit")?));
        if let Some(offset) = query.offset {
            parts.push("OFFSET ?".into());
            parameters.push(SqlValue::Integer(bound(offset, "offset")?));
        }
    }
    Ok(Some((parts.join(" "), parameters)))
}

fn bound(value: u64, what: &str) -> Result<i64> {
    i64::try_from(value).map_err(|_| Error::Invalid(format!("document {what} is too large")))
}

fn trigram_list(text: &str) -> Vec<String> {
    let lowered = text.to_lowercase();
    let chars: Vec<char> = lowered.chars().collect();
    if chars.len() < 3 {
        return Vec::new();
    }
    chars.windows(3).map(|w| w.iter().collect()).collect()
}

pub(crate) fn sql_value(value: &Value) -> Result<SqlValue> {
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
                Ok(SqlValue::Real(real(number)?))
            }
        }
        Value::String(value) => Ok(SqlValue::Text(value.clone())),
        Value::Array(_) | Value::Object(_) => {
            Err(Error::Invalid("filter values must be JSON scalars".into()))
        }
    }
}

fn real(number: &serde_json::Number) -> Result<f64> {
    match number.as_f64() {
        Some(value) => Ok(value),
        None => Err(Error::Invalid(
            "filter number is outside the f64 range".into(),
        )),
    }
}

/// Map an FTS5 parse failure to invalid input: it is the query's syntax, not a
/// storage fault, and the released client raises it from `search` too.
fn fts_error(error: rusqlite::Error) -> Error {
    let message = error.to_string();
    match message.contains("fts5") {
        true => Error::Invalid(message),
        false => Error::from(error),
    }
}

/// A serialization failure while dumping is the sink's fault when the writer
/// reported an IO error; anything else is the stored value's.
fn sink_error(error: serde_json::Error) -> Error {
    let kind = error
        .io_error_kind()
        .unwrap_or(std::io::ErrorKind::InvalidData);
    Error::Io(std::io::Error::new(kind, error))
}

fn parse(body: &str) -> Result<Value> {
    serde_json::from_str(body).map_err(Error::from)
}

fn count(c: &Connection, name: &str) -> Result<u64> {
    Ok(c.query_row(
        "SELECT count(*) FROM __beaver_documents__ WHERE collection COLLATE BINARY=?",
        [name],
        |row| row.get::<_, i64>(0),
    )? as u64)
}

fn clear(c: &Connection, name: &str) -> Result<()> {
    for table in [
        "__beaver_documents__",
        "__beaver_fts_index__",
        "__beaver_trigrams__",
    ] {
        c.execute(
            &format!("DELETE FROM {table} WHERE collection COLLATE BINARY=?"),
            [name],
        )?;
    }
    if count(c, name)? != 0 {
        return Err(Error::Invalid("document clear left rows behind".into()));
    }
    Ok(())
}

fn read_items<R: BufRead>(
    format: Format,
    mut input: R,
    flag: &AtomicBool,
    mut visit: impl FnMut((String, String)) -> Result<()>,
) -> Result<()> {
    match format {
        Format::Json => {
            let mut text = String::new();
            input.read_to_string(&mut text)?;
            check_cancel(flag)?;
            let document: Value = serde_json::from_str(&text)?;
            let object = document
                .as_object()
                .ok_or_else(|| Error::Invalid("document dump must be an object".into()))?;
            let entries = match object.get("items") {
                None => &[][..],
                Some(Value::Array(items)) => items.as_slice(),
                Some(_) => {
                    return Err(Error::Invalid(
                        "document dump requires an items array".into(),
                    ));
                }
            };
            for value in entries {
                check_cancel(flag)?;
                visit(entry(value)?)?;
            }
        }
        Format::JsonLines => {
            let mut line = String::new();
            loop {
                line.clear();
                if input.read_line(&mut line)? == 0 {
                    break;
                }
                check_cancel(flag)?;
                let text = line.trim();
                if text.is_empty() {
                    continue;
                }
                let value: Value = serde_json::from_str(text)?;
                visit(entry(&value)?)?;
            }
        }
    }
    Ok(())
}

fn entry(value: &Value) -> Result<(String, String)> {
    let object = value
        .as_object()
        .ok_or_else(|| Error::Invalid("document entry must be an object".into()))?;
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Invalid("document entry requires a string id".into()))?
        .to_owned();
    let body = object
        .get("body")
        .ok_or_else(|| Error::Invalid(format!("document {id:?} requires a body")))?;
    Ok((id, serde_json::to_string(body)?))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "docs_coverage_tests.rs"]
mod coverage_tests;
