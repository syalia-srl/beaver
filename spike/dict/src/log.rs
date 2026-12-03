#[cfg(not(target_arch = "wasm32"))]
use crate::format::file_output;
use crate::{
    Database, Error, Format, LoadStrategy, Result, Session, check_cancel, delay,
    events::{self, AutoEvent},
    field_index,
    format::{StagedOutput, publish, read_queue_items},
    log_schema,
    operation::Owner,
    parse_json, work,
};
use rusqlite::{Connection, params, types::Value as SqlValue};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
#[cfg(not(target_arch = "wasm32"))]
use std::collections::BTreeMap;
use std::{
    io::{BufRead, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use web_time::{SystemTime, UNIX_EPOCH};

pub use crate::field_index::{FieldIndex, Filter, Operator, QueryPlan};

const KIND: &str = "log";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogItem<T = Value> {
    pub timestamp: f64,
    pub data: T,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Order {
    Asc,
    Desc,
}

impl Order {
    pub fn parse(order: &str) -> Result<Self> {
        if order.eq_ignore_ascii_case("asc") {
            Ok(Self::Asc)
        } else if order.eq_ignore_ascii_case("desc") {
            Ok(Self::Desc)
        } else {
            Err(Error::Invalid(format!(
                "order must be 'ASC' or 'DESC', got {order:?}"
            )))
        }
    }

    fn sql(self) -> &'static str {
        match self {
            Self::Asc => "ASC",
            Self::Desc => "DESC",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LogRange {
    pub start: Option<f64>,
    pub end: Option<f64>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    pub order: Order,
    pub filters: Vec<Filter>,
}

impl Default for LogRange {
    fn default() -> Self {
        Self {
            start: None,
            end: None,
            limit: None,
            offset: None,
            order: Order::Asc,
            filters: Vec::new(),
        }
    }
}

impl LogRange {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn start(mut self, start: f64) -> Self {
        self.start = Some(start);
        self
    }

    pub fn end(mut self, end: f64) -> Self {
        self.end = Some(end);
        self
    }

    pub fn limit(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn offset(mut self, offset: u64) -> Self {
        self.offset = Some(offset);
        self
    }

    pub fn order(mut self, order: Order) -> Self {
        self.order = order;
        self
    }

    pub fn filter(mut self, filter: Filter) -> Self {
        self.filters.push(filter);
        self
    }
}

#[derive(Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Clone)]
pub struct Log {
    owner: Owner,
    name: String,
    indexed: Vec<String>,
    declared: Arc<AtomicBool>,
}

impl Database {
    #[cfg(not(target_arch = "wasm32"))]
    /// Report persisted field declarations in one database snapshot.
    pub async fn indexes(&self) -> Result<BTreeMap<(String, String), Vec<FieldIndex>>> {
        all_indexes(Owner::Database(self.clone())).await
    }

    pub fn log(&self, name: &str) -> Result<Log> {
        Log::new(Owner::Database(self.clone()), name, Vec::new())
    }

    pub fn indexed_log(&self, name: &str, indexed: Vec<String>) -> Result<Log> {
        Log::new(Owner::Database(self.clone()), name, indexed)
    }
}

impl Session {
    #[cfg(not(target_arch = "wasm32"))]
    /// Report field declarations visible to this session.
    pub async fn indexes(&self) -> Result<BTreeMap<(String, String), Vec<FieldIndex>>> {
        all_indexes(Owner::Session(self.clone())).await
    }

    pub fn log(&self, name: &str) -> Result<Log> {
        Log::new(Owner::Session(self.borrowed()), name, Vec::new())
    }

    pub fn indexed_log(&self, name: &str, indexed: Vec<String>) -> Result<Log> {
        Log::new(Owner::Session(self.borrowed()), name, indexed)
    }
}

impl Log {
    fn new(owner: Owner, name: &str, indexed: Vec<String>) -> Result<Self> {
        if name.is_empty() {
            return Err(Error::Invalid("log name must be nonempty".into()));
        }
        Ok(Self {
            owner,
            name: name.into(),
            declared: Arc::new(AtomicBool::new(indexed.is_empty())),
            indexed,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn indexed(&self) -> &[String] {
        &self.indexed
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
        events::topic(&self.owner.database(), KIND, &self.name)
    }

    async fn ensure_declared(&self) -> Result<()> {
        if self.indexed.is_empty() || self.declared.load(Ordering::Acquire) {
            return Ok(());
        }
        // A read-only handle never declares: declaration inserts manifest
        // rows. Reads already consult the existing manifest and fall back to a
        // full scan when the index is absent or not proven fresh.
        if self.owner.database().read_only() {
            self.declared.store(true, Ordering::Release);
            return Ok(());
        }
        let fields = self.indexed.clone();
        self.operate(true, move |c, name, _| {
            field_index::declare(c, KIND, name, &fields)
        })
        .await?;
        self.declared.store(true, Ordering::Release);
        Ok(())
    }

    /// Append one JSON value. Without a timestamp the engine uses the current
    /// Unix time in seconds. A timestamp of zero is treated as absent, matching
    /// the released Python expression `timestamp or time.time()`.
    pub async fn append(&self, data: Value) -> Result<()> {
        self.append_at(data, None).await
    }

    pub async fn append_at(&self, data: Value, timestamp: Option<f64>) -> Result<()> {
        let raw = work(move || Ok(serde_json::to_string(&data)?)).await?;
        self.append_raw(raw, timestamp).await
    }

    pub async fn append_typed<T: Serialize + Send + 'static>(&self, data: T) -> Result<()> {
        self.append_typed_at(data, None).await
    }

    pub async fn append_typed_at<T: Serialize + Send + 'static>(
        &self,
        data: T,
        timestamp: Option<f64>,
    ) -> Result<()> {
        let raw = work(move || Ok(serde_json::to_string(&data)?)).await?;
        self.append_raw(raw, timestamp).await
    }

    /// Store host-serialized text verbatim. The host owns payload validity.
    pub async fn append_raw(&self, data: String, timestamp: Option<f64>) -> Result<()> {
        let indexed = self.indexed.clone();
        let topic = self.topic();
        // 2.5 always had a Python value to put in the envelope. A raw append
        // that is not JSON has no faithful event payload, so it stores the row
        // and writes no event rather than inventing a different value. The
        // parse only runs when the bus is active, so a cold writer does not
        // parse a large payload twice.
        let notice = topic.event("log", || {
            let value = crate::parse_json(&data).ok()?;
            Some(json!({"data": value}))
        });
        self.operate_notify(notice.into_iter().collect(), move |c, name, flag| {
            field_index::declare(c, KIND, name, &indexed)?;
            let fields = field_index::declared_fields(c, KIND, name)?;
            append_one(c, &name, &data, timestamp, &fields, flag)
        })
        .await
    }

    pub async fn append_batch(&self, entries: Vec<(Option<f64>, Value)>) -> Result<()> {
        let entries = work(move || {
            entries
                .into_iter()
                .map(|(timestamp, data)| Ok((timestamp, serde_json::to_string(&data)?)))
                .collect::<Result<Vec<_>>>()
        })
        .await?;
        self.append_batch_raw(entries).await
    }

    pub async fn append_batch_typed<T: Serialize + Send + 'static>(
        &self,
        entries: Vec<(Option<f64>, T)>,
    ) -> Result<()> {
        let entries = work(move || {
            entries
                .into_iter()
                .map(|(timestamp, data)| Ok((timestamp, serde_json::to_string(&data)?)))
                .collect::<Result<Vec<_>>>()
        })
        .await?;
        self.append_batch_raw(entries).await
    }

    /// Apply a buffered batch atomically. The batch seeds its monotonic clock
    /// from the current maximum timestamp and never emits a duplicate.
    pub async fn append_batch_raw(&self, entries: Vec<(Option<f64>, String)>) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let indexed = self.indexed.clone();
        self.operate(true, move |c, name, flag| {
            field_index::declare(c, KIND, name, &indexed)?;
            let fields = field_index::declared_fields(c, KIND, name)?;
            let mut last = max_timestamp(c, name)?.unwrap_or(0.0);
            if !last.is_finite() {
                return Err(Error::Invalid(
                    "cannot append a batch after a nonfinite timestamp".into(),
                ));
            }
            last = last.max(0.0);
            for (timestamp, data) in entries {
                check_cancel(flag)?;
                let mut timestamp = match timestamp {
                    Some(timestamp) => timestamp,
                    None => now()?,
                };
                validate_timestamp(timestamp)?;
                if timestamp <= last {
                    timestamp = bump(last)
                        .ok_or_else(|| Error::Invalid("timestamp space is exhausted".into()))?;
                }
                validate_timestamp(timestamp)?;
                last = timestamp;
                append_one_at(c, name, &data, timestamp, &fields, flag)?;
            }
            Ok(())
        })
        .await
    }

    pub async fn range(&self, query: LogRange) -> Result<Vec<LogItem>> {
        let rows = self.range_raw(query).await?;
        work(move || {
            rows.into_iter()
                .map(|item| {
                    Ok(LogItem {
                        timestamp: item.timestamp,
                        data: parse_json(&item.data)?,
                    })
                })
                .collect()
        })
        .await
    }

    pub async fn range_typed<T: DeserializeOwned + Send + 'static>(
        &self,
        query: LogRange,
    ) -> Result<Vec<LogItem<T>>> {
        let rows = self.range_raw(query).await?;
        work(move || {
            rows.into_iter()
                .map(|item| {
                    Ok(LogItem {
                        timestamp: item.timestamp,
                        data: serde_json::from_str(&item.data)?,
                    })
                })
                .collect()
        })
        .await
    }

    pub async fn range_raw(&self, query: LogRange) -> Result<Vec<LogItem<String>>> {
        self.ensure_declared().await?;
        self.operate(false, move |c, name, flag| {
            select_rows(c, name, &query, flag)
        })
        .await
    }

    pub async fn count(&self) -> Result<u64> {
        self.operate(false, |c, name, _| count_rows(c, name)).await
    }

    pub async fn clear(&self) -> Result<()> {
        let notices = self
            .topic()
            .event("clear", || Some(json!({})))
            .into_iter()
            .collect();
        self.operate_notify(notices, |c, name, _| clear_rows(c, name))
            .await
    }

    pub async fn indexes(&self) -> Result<Vec<FieldIndex>> {
        self.ensure_declared().await?;
        self.operate(false, |c, name, _| index_report(c, KIND, name))
            .await
    }

    pub async fn explain(&self, filters: &[Filter]) -> Result<QueryPlan> {
        self.ensure_declared().await?;
        let filters = filters.to_vec();
        self.operate(false, move |c, name, _| {
            let complete = trusted_manifest(c, name)?;
            let (_, _, indexed, scanned) = field_index::plan_filters(
                KIND,
                name,
                &filters,
                &complete,
                "l.timestamp",
                "data",
                "l",
            )?;
            Ok(QueryPlan {
                indexed,
                scanned,
                estimated_rows: count_rows(c, name)?,
            })
        })
        .await
    }

    /// Backfill the field index and mark the target fields complete in one
    /// transaction. A subset rebuild replaces only the named fields, so the
    /// fields it does not name keep their projections and queries keep
    /// answering from them. A failure leaves the previous rows and
    /// completeness flags intact.
    pub async fn reindex(&self, fields: Option<Vec<String>>) -> Result<u64> {
        let subset = matches!(&fields, Some(fields) if !fields.is_empty());
        let target = match fields {
            Some(fields) if !fields.is_empty() => fields,
            _ => self.indexed.clone(),
        };
        if target.is_empty() {
            return Ok(0);
        }
        self.operate(true, move |c, name, flag| {
            field_index::declare(c, KIND, name, &target)?;
            // Only marker rows prove that this engine projected every item, and
            // a subset rebuild neither adds nor removes them. Other fields'
            // flags say nothing about this file: a released writer may have
            // left them set on an index that was already stale.
            let proven = fresh(c, name)?;
            field_index::clear_fields(c, KIND, name, &target)?;
            if !subset {
                field_index::clear_markers(c, KIND, name)?;
                if !proven {
                    let others = field_index::manifest(c, KIND, name)?
                        .into_keys()
                        .filter(|field| !target.contains(field))
                        .collect::<Vec<_>>();
                    field_index::downgrade_fields(c, KIND, name, &others)?;
                }
            }
            let mut rows = Vec::new();
            {
                let mut statement = c.prepare(
                    "SELECT timestamp, data FROM __beaver_logs__
                     WHERE log_name COLLATE BINARY=? ORDER BY timestamp ASC",
                )?;
                let mut cursor = statement.query([name])?;
                while let Some(row) = cursor.next()? {
                    check_cancel(flag)?;
                    rows.push((row.get::<_, f64>(0)?, row.get::<_, String>(1)?));
                }
            }
            for (timestamp, data) in &rows {
                check_cancel(flag)?;
                let item = parse_json(data)?;
                let key = timestamp.to_string();
                // Replace this item's projections for the target fields only. A
                // full rebuild of a narrow handle must not delete the fields a
                // wider handle declared and still trusts.
                field_index::project_item(c, KIND, name, &key, &item, &target)?;
                if !subset {
                    // The markers were cleared above and every row of this log
                    // is visited, so this rebuild restores them one by one.
                    field_index::insert_marker(c, KIND, name, &key)?;
                }
            }
            if !subset {
                // Every payload row was projected in this transaction, so the
                // log earns the stamp that a bypassing writer would have
                // removed. A selective rebuild proves nothing about the rows it
                // did not visit, so it keeps the previous state.
                log_schema::mark_covered(c, name)?;
            }
            if !subset || proven {
                field_index::mark_complete(c, KIND, name, &target)?;
            }
            Ok(rows.len() as u64)
        })
        .await
    }

    pub async fn dump<W: Write + Send + 'static>(
        &self,
        format: Format,
        mut output: W,
    ) -> Result<W> {
        self.ensure_declared().await?;
        self.operate(false, move |c, name, flag| {
            if format == Format::Json {
                output.write_all(b"{\"metadata\":")?;
                serde_json::to_writer(
                    &mut output,
                    &json!({
                        "type": "Log",
                        "name": name,
                        "count": count_rows(c, name)?,
                    }),
                )?;
                output.write_all(b",\"items\":[")?;
            }
            let mut first = true;
            let mut statement = c.prepare(
                "SELECT timestamp, data FROM __beaver_logs__
                 WHERE log_name COLLATE BINARY=? ORDER BY timestamp ASC",
            )?;
            let mut rows = statement.query([name])?;
            while let Some(row) = rows.next()? {
                check_cancel(flag)?;
                let timestamp: f64 = row.get(0)?;
                let raw: String = row.get(1)?;
                if !timestamp.is_finite() {
                    return Err(Error::Invalid(
                        "nonfinite log timestamp cannot be exported as portable JSON".into(),
                    ));
                }
                let data = parse_json(&raw)?;
                if format == Format::Json && !first {
                    output.write_all(b",")?;
                }
                first = false;
                serde_json::to_writer(&mut output, &json!({"timestamp": timestamp, "data": data}))?;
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

    pub async fn export_staged<S>(&self, format: Format, output: S) -> Result<S::Published>
    where
        S: StagedOutput + Send + 'static,
        S::Published: Send + 'static,
    {
        let output = self.dump(format, output).await?;
        publish(output).await
    }

    /// Stream into a sibling temporary file and atomically replace the destination.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn export_file(&self, format: Format, path: std::path::PathBuf) -> Result<()> {
        self.export_staged(format, file_output(path).await?).await
    }

    /// Parse the entire document before acquiring a writer. Imported
    /// timestamps are preserved unless they collide.
    pub async fn load<R: BufRead + Send + 'static>(
        &self,
        format: Format,
        strategy: LoadStrategy,
        input: R,
    ) -> Result<()> {
        let cancellation = crate::Cancellation::new();
        let flag = cancellation.flag();
        let entries = work(move || {
            let mut entries = Vec::new();
            read_queue_items(format, input, &flag, |item: ImportItem| {
                check_cancel(&flag)?;
                entries.push((item.timestamp, serde_json::to_string(&item.data)?));
                Ok(())
            })?;
            Ok(entries)
        })
        .await?;
        self.load_raw(strategy, entries).await
    }

    /// Apply host-decoded entries atomically. Raw data stays byte-for-byte.
    /// 2.5 reached the decorated `clear` and `log` per item, so a successful
    /// import publishes `clear` on overwrite and one `log` per entry. The
    /// payload uses the stored JSON value, never the manager's value model.
    pub async fn load_raw(
        &self,
        strategy: LoadStrategy,
        entries: Vec<(Option<f64>, String)>,
    ) -> Result<()> {
        if entries.is_empty() {
            return match strategy {
                LoadStrategy::Overwrite => self.clear().await,
                LoadStrategy::Append => Ok(()),
            };
        }
        let indexed = self.indexed.clone();
        let topic = self.topic();
        let mut notices = Vec::new();
        if topic.active() {
            if strategy == LoadStrategy::Overwrite {
                notices.extend(topic.event("clear", || Some(json!({}))));
            }
            for (_, data) in &entries {
                // A raw entry that is not JSON has no faithful payload, as in
                // `append_raw`; the row is still stored.
                if let Ok(value) = crate::parse_json(data) {
                    notices.extend(topic.event("log", || Some(json!({"data": value}))));
                }
            }
        }
        self.operate_notify(notices, move |c, name, flag| {
            if strategy == LoadStrategy::Overwrite {
                clear_rows(c, name)?;
            }
            field_index::declare(c, KIND, name, &indexed)?;
            let fields = field_index::declared_fields(c, KIND, name)?;
            for (timestamp, data) in entries {
                check_cancel(flag)?;
                append_one(c, name, &data, timestamp, &fields, flag)?;
            }
            Ok(())
        })
        .await
    }

    /// Create a timestamp cursor. The boundary is captured on the first wait,
    /// matching an async generator that starts when first polled.
    pub fn live(&self, poll_interval: Duration) -> LogCursor {
        LogCursor {
            log: self.clone(),
            last: None,
            poll_interval,
            stop: CancelToken::new(),
        }
    }

    /// Wait for the first entry strictly newer than `after`. With `None` the
    /// boundary is the current Unix time. No SQLite lock is held while waiting.
    pub async fn next_live(
        &self,
        after: Option<f64>,
        poll_interval: Duration,
        stop: &CancelToken,
    ) -> Result<Option<(f64, LogItem<String>)>> {
        let boundary = match after {
            Some(boundary) => {
                validate_timestamp(boundary)?;
                boundary
            }
            None => now()?,
        };
        loop {
            if stop.is_cancelled() {
                return Ok(None);
            }
            let rows = self.since_raw(boundary).await?;
            if let Some(item) = rows.into_iter().next() {
                return Ok(Some((item.timestamp, item)));
            }
            if poll_interval.is_zero() {
                futures_lite::future::yield_now().await;
            } else {
                delay(poll_interval).await;
            }
        }
    }

    async fn since_raw(&self, after: f64) -> Result<Vec<LogItem<String>>> {
        self.operate(false, move |c, name, flag| {
            let mut statement = c.prepare_cached(
                "SELECT timestamp, data FROM __beaver_logs__
                 WHERE log_name COLLATE BINARY=? AND timestamp > ?
                 ORDER BY timestamp ASC",
            )?;
            let mut rows = statement.query(params![name, after])?;
            let mut items = Vec::new();
            while let Some(row) = rows.next()? {
                check_cancel(flag)?;
                items.push(LogItem {
                    timestamp: row.get(0)?,
                    data: row.get(1)?,
                });
            }
            Ok(items)
        })
        .await
    }
}

pub struct LogCursor {
    log: Log,
    last: Option<f64>,
    poll_interval: Duration,
    stop: CancelToken,
}

impl LogCursor {
    pub fn token(&self) -> CancelToken {
        self.stop.clone()
    }

    pub fn cancel(&self) {
        self.stop.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.stop.is_cancelled()
    }

    pub async fn next_raw(&mut self) -> Result<Option<LogItem<String>>> {
        let after = match self.last {
            Some(boundary) => Some(boundary),
            None => {
                let boundary = now()?;
                self.last = Some(boundary);
                Some(boundary)
            }
        };
        match self
            .log
            .next_live(after, self.poll_interval, &self.stop)
            .await?
        {
            Some((timestamp, item)) => {
                self.last = Some(timestamp);
                Ok(Some(item))
            }
            None => Ok(None),
        }
    }

    pub async fn next(&mut self) -> Result<Option<LogItem>> {
        match self.next_raw().await? {
            Some(item) => Ok(Some(LogItem {
                timestamp: item.timestamp,
                data: parse_json(&item.data)?,
            })),
            None => Ok(None),
        }
    }

    pub async fn next_typed<T: DeserializeOwned + Send + 'static>(
        &mut self,
    ) -> Result<Option<LogItem<T>>> {
        match self.next_raw().await? {
            Some(item) => Ok(Some(LogItem {
                timestamp: item.timestamp,
                data: serde_json::from_str(&item.data)?,
            })),
            None => Ok(None),
        }
    }
}

#[derive(Deserialize)]
struct ImportItem {
    #[serde(default)]
    timestamp: Option<f64>,
    #[serde(deserialize_with = "crate::deserialize_json_value")]
    data: Value,
}

fn now() -> Result<f64> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| Error::Invalid(error.to_string()))?;
    let seconds = duration.as_secs_f64();
    validate_timestamp(seconds)?;
    Ok(seconds)
}

fn validate_timestamp(timestamp: f64) -> Result<()> {
    if !timestamp.is_finite() {
        return Err(Error::Invalid("log timestamp must be finite".into()));
    }
    Ok(())
}

/// Advance by one microsecond when that is representable; otherwise step to the
/// next f64 so a collision at a large magnitude still makes progress.
fn bump(timestamp: f64) -> Option<f64> {
    let candidate = timestamp + 1e-6;
    if candidate.is_finite() && candidate > timestamp {
        return Some(candidate);
    }
    let bits = timestamp.to_bits();
    let candidate = if timestamp >= 0.0 {
        f64::from_bits(bits + 1)
    } else {
        f64::from_bits(bits - 1)
    };
    (candidate.is_finite() && candidate > timestamp).then_some(candidate)
}

fn duplicate(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation
                && (code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
                    || code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
    )
}

fn insert_row(c: &Connection, name: &str, timestamp: f64, data: &str) -> Result<()> {
    c.prepare_cached(
        "INSERT OR ABORT INTO __beaver_logs__ (log_name, timestamp, data) VALUES (?, ?, ?)",
    )?
    .execute(params![name, timestamp, data])?;
    Ok(())
}

fn max_timestamp(c: &Connection, name: &str) -> Result<Option<f64>> {
    Ok(c.query_row(
        "SELECT MAX(timestamp) FROM __beaver_logs__ WHERE log_name COLLATE BINARY=?",
        [name],
        |row| row.get::<_, Option<f64>>(0),
    )?)
}

fn insert_exact(
    c: &Connection,
    name: &str,
    timestamp: f64,
    data: &str,
    flag: &AtomicBool,
) -> Result<f64> {
    validate_timestamp(timestamp)?;
    // A taken timestamp moves to the first free released microstep after it,
    // not past the current maximum: a backdated append must stay before the
    // entries that follow it, as the released Python writer did.
    let mut timestamp = first_free(c, name, timestamp, flag)?;
    loop {
        check_cancel(flag)?;
        validate_timestamp(timestamp)?;
        match insert_row(c, name, timestamp, data) {
            Ok(()) => return Ok(timestamp),
            Err(Error::Sql(error)) if duplicate(&error) => {
                timestamp = retry_after_duplicate(c, name, timestamp, Error::Sql(error))?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Decide what a duplicate insert means. A row that now holds our timestamp
/// means a writer slipped in after the free-slot probe, so the append steps
/// over it; any other unique violation is a real error and stays as it is.
fn retry_after_duplicate(c: &Connection, name: &str, timestamp: f64, error: Error) -> Result<f64> {
    if !occupied(c, name, timestamp)? {
        return Err(error);
    }
    bump(timestamp).ok_or_else(|| Error::Invalid("log timestamp space is exhausted".into()))
}

/// The first timestamp at or after `timestamp` that no row of this log holds.
/// Only a row at the candidate moves it: rows below it were already passed, and
/// the first row above it proves the candidate is free. Re-bumping for a row
/// below the candidate would skip a free microstep whenever the log holds an
/// off-grid timestamp, because the cursor keeps rows read before the bump.
/// Every occupant is visited, however many there are, and cancellation is
/// honoured while the run is walked.
fn first_free(c: &Connection, name: &str, timestamp: f64, flag: &AtomicBool) -> Result<f64> {
    let mut candidate = timestamp;
    let mut statement = c.prepare_cached(
        "SELECT timestamp FROM __beaver_logs__
         WHERE log_name COLLATE BINARY=? AND timestamp>=? ORDER BY timestamp ASC",
    )?;
    let mut cursor = statement.query(params![name, candidate])?;
    while let Some(row) = cursor.next()? {
        check_cancel(flag)?;
        let occupied = row.get::<_, f64>(0)?;
        if occupied > candidate {
            break;
        }
        if occupied == candidate {
            candidate = bump(candidate)
                .ok_or_else(|| Error::Invalid("log timestamp space is exhausted".into()))?;
        }
    }
    Ok(candidate)
}

fn occupied(c: &Connection, name: &str, timestamp: f64) -> Result<bool> {
    let mut statement = c.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM __beaver_logs__
         WHERE log_name COLLATE BINARY=? AND timestamp=?)",
    )?;
    statement
        .query_row(params![name, timestamp], |row| row.get(0))
        .map_err(Error::from)
}

/// No payload writer and no index writer has touched this log: it holds no
/// rows and its field index holds nothing, not even a stale projection or a
/// marker whose payload was removed. Only such a log can earn coverage from
/// the first append, because every index row afterwards comes from that same
/// transaction. A log with even one residual row stays untrusted until a full
/// rebuild proves it.
fn untouched(c: &Connection, name: &str) -> Result<bool> {
    Ok(c.query_row(
        &format!(
            "SELECT NOT EXISTS(SELECT 1 FROM {} WHERE log_name COLLATE BINARY=?)
                AND NOT EXISTS(SELECT 1 FROM {} WHERE kind=? AND name=?)",
            log_schema::TABLE,
            field_index::TABLE
        ),
        params![name, KIND, name],
        |row| row.get(0),
    )?)
}

fn append_one(
    c: &Connection,
    name: &str,
    data: &str,
    timestamp: Option<f64>,
    fields: &[String],
    flag: &AtomicBool,
) -> Result<()> {
    let timestamp = match timestamp {
        Some(timestamp) if timestamp != 0.0 => timestamp,
        _ => now()?,
    };
    append_one_at(c, name, data, timestamp, fields, flag)
}

fn append_one_at(
    c: &Connection,
    name: &str,
    data: &str,
    timestamp: f64,
    fields: &[String],
    flag: &AtomicBool,
) -> Result<()> {
    check_cancel(flag)?;
    let parsed = if fields.is_empty() {
        None
    } else {
        parse_json(data).ok()
    };
    let degraded = !fields.is_empty() && parsed.is_none();
    // A raw writer may have left this log unproven; only a stamp that was
    // already there, or a log no writer ever touched, can be certified by the
    // projection this append performs.
    let covered = log_schema::covered(c, name)?;
    let initial = !covered && untouched(c, name)?;
    let timestamp = insert_exact(c, name, timestamp, data, flag)?;
    check_cancel(flag)?;
    if let Some(item) = parsed {
        field_index::index_item(c, KIND, name, &timestamp.to_string(), &item, fields)?;
        if covered || initial {
            // The insert trigger cleared the stamp for this log. Every declared
            // field now has a row and a marker for this item, and for a log
            // that was empty and unindexed those are all its index rows, so
            // coverage holds from here on.
            log_schema::mark_covered(c, name)?;
        }
    } else if degraded {
        // A nonportable host payload cannot be projected. Stop trusting every
        // complete flag for this log rather than leave a silently stale index.
        field_index::downgrade(c, KIND, name)?;
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
async fn all_indexes(owner: Owner) -> Result<BTreeMap<(String, String), Vec<FieldIndex>>> {
    owner
        .operate(false, |c, flag| {
            let mut reports = BTreeMap::new();
            if !crate::migrate::table_exists(c, field_index::MANIFEST)? {
                return Ok(reports);
            }
            let mut statement = c.prepare_cached(&format!(
                "SELECT DISTINCT kind, name FROM {}",
                field_index::MANIFEST
            ))?;
            let pairs = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for pair in pairs {
                check_cancel(flag)?;
                let (kind, name) = pair?;
                let report = index_report(c, &kind, &name)?;
                reports.insert((kind, name), report);
            }
            Ok(reports)
        })
        .await
}

fn index_report(c: &Connection, kind: &str, name: &str) -> Result<Vec<FieldIndex>> {
    let mut indexes = field_index::field_indexes(c, kind, name)?;
    if kind == KIND && !fresh(c, name)? {
        // The flag describes the last projection, not the file.
        for index in &mut indexes {
            index.complete = false;
        }
    }
    Ok(indexes)
}

fn count_rows(c: &Connection, name: &str) -> Result<u64> {
    Ok(c.query_row(
        "SELECT count(*) FROM __beaver_logs__ WHERE log_name COLLATE BINARY=?",
        [name],
        |row| row.get::<_, i64>(0),
    )? as u64)
}

/// The index still describes the file: no payload write bypassed its
/// projections since they were completed, and it projected exactly as many
/// items as the log holds. Anything else may have arrived through a writer that
/// does not maintain this index, so no filter may trust the flags.
///
/// The stamp is the strong half. Marker count alone cannot see an in-place
/// `UPDATE` or a `DELETE` plus `INSERT` that keeps the count, and the released
/// 2.5 writer leaves no markers at all. Only a stamp written after this engine
/// projected every row proves content, because the payload triggers remove it
/// on any later write. A file without one therefore scans until `reindex`
/// rebuilds it, which trades speed for never hiding a row.
fn fresh(c: &Connection, name: &str) -> Result<bool> {
    if !log_schema::covered(c, name)? {
        return Ok(false);
    }
    Ok(field_index::indexed_items(c, KIND, name)? == count_rows(c, name)?)
}

/// Completeness flags, but only for a log whose index is provably current.
fn trusted_manifest(
    c: &Connection,
    name: &str,
) -> Result<std::collections::BTreeMap<String, bool>> {
    if fresh(c, name)? {
        field_index::manifest(c, KIND, name)
    } else {
        Ok(std::collections::BTreeMap::new())
    }
}

fn clear_rows(c: &Connection, name: &str) -> Result<()> {
    c.prepare_cached("DELETE FROM __beaver_logs__ WHERE log_name COLLATE BINARY=?")?
        .execute([name])?;
    field_index::clear_index(c, KIND, name)?;
    // Nothing is left to project, so empty rows and an empty index agree: the
    // stamp is as true here as it is after a full rebuild.
    log_schema::mark_covered(c, name)?;
    Ok(())
}

fn select_rows(
    c: &Connection,
    name: &str,
    query: &LogRange,
    flag: &AtomicBool,
) -> Result<Vec<LogItem<String>>> {
    if let Some(start) = query.start {
        validate_timestamp(start)?;
    }
    if let Some(end) = query.end {
        validate_timestamp(end)?;
    }
    let mut sql = String::from(
        "SELECT l.timestamp, l.data FROM __beaver_logs__ AS l
         WHERE l.log_name COLLATE BINARY = ?",
    );
    let mut parameters = vec![SqlValue::Text(name.to_owned())];
    if let Some(start) = query.start {
        sql.push_str(" AND l.timestamp >= ?");
        parameters.push(SqlValue::Real(start));
    }
    if let Some(end) = query.end {
        sql.push_str(" AND l.timestamp <= ?");
        parameters.push(SqlValue::Real(end));
    }
    if !query.filters.is_empty() {
        let complete = trusted_manifest(c, name)?;
        let (clauses, values, _, _) = field_index::plan_filters(
            KIND,
            name,
            &query.filters,
            &complete,
            "l.timestamp",
            "data",
            "l",
        )?;
        for clause in clauses {
            sql.push_str(" AND (");
            sql.push_str(&clause);
            sql.push(')');
        }
        parameters.extend(values);
    }
    sql.push_str(" ORDER BY l.timestamp ");
    sql.push_str(query.order.sql());
    if let Some(limit) = query.limit {
        let limit =
            i64::try_from(limit).map_err(|_| Error::Invalid("range limit is too large".into()))?;
        sql.push_str(" LIMIT ?");
        parameters.push(SqlValue::Integer(limit));
    }
    if let Some(offset) = query.offset {
        if query.limit.is_none() {
            sql.push_str(" LIMIT -1");
        }
        let offset = i64::try_from(offset)
            .map_err(|_| Error::Invalid("range offset is too large".into()))?;
        sql.push_str(" OFFSET ?");
        parameters.push(SqlValue::Integer(offset));
    }

    let mut statement = c.prepare(&sql)?;
    let mut rows = statement.query(rusqlite::params_from_iter(parameters))?;
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        check_cancel(flag)?;
        items.push(LogItem {
            timestamp: row.get(0)?,
            data: row.get(1)?,
        });
    }
    Ok(items)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "log_coverage_tests.rs"]
mod coverage_tests;
