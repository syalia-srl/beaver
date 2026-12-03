use crate::{
    Database, Error, Format, LoadStrategy, Result, Session, check_cancel, delay,
    events::{self, AutoEvent},
    format::read_queue_items,
    operation::Owner,
    parse_json, work,
};
use futures_lite::future::race;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    io::{BufRead, Write},
    sync::atomic::AtomicBool,
    time::Duration,
};
use web_time::{Instant, SystemTime};

#[derive(Clone)]
pub struct Queue {
    owner: Owner,
    name: String,
    use_manager_lock: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueItem<T = Value> {
    pub priority: f64,
    pub timestamp: f64,
    pub data: T,
}

impl Database {
    pub fn queue(&self, name: &str) -> Result<Queue> {
        Queue::new(Owner::Database(self.clone()), name)
    }
}

impl Session {
    pub fn queue(&self, name: &str) -> Result<Queue> {
        Queue::new(Owner::Session(self.borrowed()), name)
    }
}

const ORDERED: &str = "SELECT rowid, priority, timestamp, data FROM __beaver_priority_queues__
                       WHERE queue_name COLLATE BINARY=? ORDER BY priority, timestamp, rowid";
const HEAD: &str = "SELECT rowid, priority, timestamp, data FROM __beaver_priority_queues__
                    WHERE queue_name COLLATE BINARY=? ORDER BY priority, timestamp, rowid LIMIT 1";
const INSERT: &str = "INSERT OR ABORT INTO __beaver_priority_queues__
                      (queue_name, priority, timestamp, data) VALUES (?,?,?,?)";

impl Queue {
    fn new(owner: Owner, name: &str) -> Result<Self> {
        if name.is_empty() {
            return Err(Error::Invalid("queue name must be nonempty".into()));
        }
        Ok(Self {
            owner,
            name: name.into(),
            use_manager_lock: false,
        })
    }

    #[cfg(feature = "python")]
    pub(crate) fn with_manager_lock(mut self) -> Self {
        self.use_manager_lock = true;
        self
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
        events::topic(&self.owner.database(), "queue", &self.name)
    }

    pub async fn put(&self, data: Value, priority: f64) -> Result<()> {
        self.put_typed(data, priority).await
    }

    pub async fn put_typed<T: Serialize + Send + 'static>(
        &self,
        data: T,
        priority: f64,
    ) -> Result<()> {
        let raw = work(move || Ok(serde_json::to_string(&data)?)).await?;
        self.put_raw(raw, priority).await
    }

    /// Store pre-serialized host JSON verbatim. The host owns validation.
    pub async fn put_raw(&self, data: String, priority: f64) -> Result<()> {
        let notices = self
            .topic()
            .event("put", || Some(json!({})))
            .into_iter()
            .collect();
        let name = self.name.clone();
        self.owner
            .internal_write_notify("queue", &self.name, notices, move |c, _| {
                insert(c, &name, priority, &data)
            })
            .await
    }

    pub async fn peek(&self) -> Result<Option<QueueItem>> {
        self.peek_with(|item| decode(item, parse)).await
    }

    pub async fn peek_typed<T: DeserializeOwned + Send + 'static>(
        &self,
    ) -> Result<Option<QueueItem<T>>> {
        self.peek_with(|item| decode(item, typed)).await
    }

    pub async fn peek_raw(&self) -> Result<Option<QueueItem<String>>> {
        self.peek_with(Ok).await
    }

    async fn peek_with<T: Send + 'static>(
        &self,
        convert: impl FnOnce(QueueItem<String>) -> Result<QueueItem<T>> + Send + 'static,
    ) -> Result<Option<QueueItem<T>>> {
        self.operate(false, move |c, name, _| {
            c.query_row(HEAD, [name], read_row)
                .optional()?
                .map(|(_, item)| convert(item))
                .transpose()
        })
        .await
    }

    pub async fn get(&self, block: bool, timeout: Option<Duration>) -> Result<QueueItem> {
        self.get_with(block, timeout, parse).await
    }

    pub async fn get_typed<T: DeserializeOwned + Send + 'static>(
        &self,
        block: bool,
        timeout: Option<Duration>,
    ) -> Result<QueueItem<T>> {
        self.get_with(block, timeout, typed).await
    }

    pub async fn get_raw(
        &self,
        block: bool,
        timeout: Option<Duration>,
    ) -> Result<QueueItem<String>> {
        self.get_with(block, timeout, |raw| Ok(raw.to_owned()))
            .await
    }

    /// Decode a complete item inside the dequeue operation, before any
    /// deletion, and return the caller's conversion of it.
    ///
    /// [`get_with`](Self::get_with) is the data-only form used by native and
    /// Python callers. A binding that also renders the SQLite fields uses this
    /// form so a value that cannot be represented fails before the row is
    /// consumed.
    pub(crate) async fn get_mapped<T: Send + 'static>(
        &self,
        block: bool,
        timeout: Option<Duration>,
        convert: impl Fn(QueueItem<String>) -> Result<T> + Send + Sync + 'static,
    ) -> Result<T> {
        let convert = std::sync::Arc::new(convert);
        if !block {
            return self.try_pop(convert, None).await?.ok_or(Error::QueueEmpty);
        }

        let start = Instant::now();
        let deadline = timeout.map(|duration| (start, duration));
        let wait = async {
            loop {
                // Outside a scope, an idle poll only leases a reader. The
                // write attempt re-selects under SQLite's writer lock.
                if (matches!(self.owner, Owner::Session(_)) || self.has_item().await?)
                    && let Some(item) = self.try_pop(convert.clone(), deadline).await?
                {
                    return Ok(item);
                }
                if matches!(self.owner, Owner::Session(_)) && timeout.is_none() {
                    return Err(Error::Invalid(
                        "unbounded get on an empty queue requires an unscoped handle".into(),
                    ));
                }
                delay(Duration::from_millis(100)).await;
            }
        };

        match timeout {
            None => wait.await,
            Some(duration) if duration.is_zero() => {
                let mut queue = self.clone();
                if let Owner::Database(db) = &mut queue.owner {
                    db.timeout = Some(Duration::ZERO);
                }
                match queue.try_pop(convert.clone(), None).await {
                    Ok(Some(item)) => Ok(item),
                    Ok(None) | Err(Error::LockTimeout) => Err(Error::QueueTimeout),
                    Err(error) => Err(error),
                }
            }
            Some(duration) => {
                race(wait, async {
                    crate::wait_timeout(duration).await;
                    Err(Error::QueueTimeout)
                })
                .await
            }
        }
    }

    /// Decode inside the dequeue operation, before any deletion. A binding
    /// decoder must be synchronous, non-reentrant, and free of delivery side effects.
    pub async fn get_with<T: Send + 'static>(
        &self,
        block: bool,
        timeout: Option<Duration>,
        decode_data: impl Fn(&str) -> Result<T> + Send + Sync + 'static,
    ) -> Result<QueueItem<T>> {
        let decoder = std::sync::Arc::new(decode_data);
        self.get_mapped(block, timeout, move |item| decode(item, |raw| decoder(raw)))
            .await
    }

    async fn has_item(&self) -> Result<bool> {
        self.operate(false, |c, name, _| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM __beaver_priority_queues__ WHERE queue_name COLLATE BINARY=?)",
                [name], |row| row.get(0),
            )?)
        }).await
    }

    async fn try_pop<T: Send + 'static>(
        &self,
        convert: std::sync::Arc<impl Fn(QueueItem<String>) -> Result<T> + Send + Sync + 'static>,
        deadline: Option<(Instant, Duration)>,
    ) -> Result<Option<T>> {
        if self.use_manager_lock {
            let name = format!("__internal_lock__queue__{}", self.name);
            let options = crate::LockOptions {
                timeout: Some(Duration::from_secs(5)),
                lock_ttl: Duration::from_secs(5),
                poll_interval: Duration::from_millis(5),
            };
            let lock = match &self.owner {
                Owner::Database(db) => db.lock_with(&name, options)?,
                Owner::Session(session) => session.lock_with(&name, options)?,
            };
            let block =
                !matches!(&self.owner, Owner::Database(db) if db.timeout == Some(Duration::ZERO));
            return lock.run(block, self.pop_locked(convert, deadline)).await;
        }
        self.pop_locked(convert, deadline).await
    }

    async fn pop_locked<T: Send + 'static>(
        &self,
        convert: std::sync::Arc<impl Fn(QueueItem<String>) -> Result<T> + Send + Sync + 'static>,
        deadline: Option<(Instant, Duration)>,
    ) -> Result<Option<T>> {
        let topic = self.topic();
        let notice = topic.event("get", || Some(json!({})));
        let active = notice.is_some();
        let result = self
            .operate(true, move |c, name, flag| {
                let Some((id, item)) = c.query_row(HEAD, [name], read_row).optional()? else {
                    return Ok(None);
                };
                let converted = convert(item)?;
                check_cancel(flag)?;
                if deadline.is_some_and(|(start, limit)| start.elapsed() >= limit) {
                    return Err(Error::QueueTimeout);
                }
                if c.execute("DELETE FROM __beaver_priority_queues__ WHERE rowid=?", [id])? != 1 {
                    return Err(Error::Invalid("queue head was not deleted".into()));
                }
                events::write(c, notice.as_ref())?;
                Ok(Some(converted))
            })
            .await?;
        if active && result.is_some() {
            self.owner.database().channels().wake();
        }
        Ok(result)
    }

    pub async fn count(&self) -> Result<u64> {
        self.operate(false, |c, name, _| count(c, name)).await
    }

    pub async fn clear(&self) -> Result<()> {
        self.operate(true, |c, name, _| clear(c, name)).await
    }

    /// Capture an ordered snapshot and release the connection before yielding
    /// control to the caller. Space is proportional to the captured rows.
    pub async fn snapshot_raw(&self) -> Result<Vec<QueueItem<String>>> {
        self.operate(false, |c, name, flag| {
            let mut items = Vec::new();
            scan(c, name, flag, |item| {
                items.push(item);
                Ok(())
            })?;
            Ok(items)
        })
        .await
    }

    /// Capture a snapshot asynchronously, then iterate over its owned values.
    pub async fn iter(&self) -> Result<impl futures_lite::Stream<Item = QueueItem> + use<>> {
        self.iter_with(parse).await
    }

    pub async fn iter_typed<T: DeserializeOwned + Send + 'static>(
        &self,
    ) -> Result<impl futures_lite::Stream<Item = QueueItem<T>> + use<T>> {
        self.iter_with(typed).await
    }

    async fn iter_with<T: Send + 'static>(
        &self,
        decode_data: impl Fn(&str) -> Result<T> + Send + 'static,
    ) -> Result<futures_lite::stream::Iter<std::vec::IntoIter<QueueItem<T>>>> {
        self.operate(false, move |c, name, flag| {
            let mut items = Vec::new();
            scan(c, name, flag, |item| {
                items.push(decode(item, &decode_data)?);
                Ok(())
            })?;
            Ok(futures_lite::stream::iter(items))
        })
        .await
    }

    pub async fn dump<W: Write + Send + 'static>(
        &self,
        format: Format,
        mut output: W,
    ) -> Result<W> {
        self.operate(false, move |c, name, flag| {
            if format == Format::Json {
                let date: String = c.query_row(
                    "SELECT strftime('%Y-%m-%dT%H:%M:%f+00:00','now')",
                    [],
                    |row| row.get(0),
                )?;
                output.write_all(b"{\"metadata\":")?;
                serde_json::to_writer(
                    &mut output,
                    &json!({
                        "type": "Queue", "name": name, "count": count(c, name)?, "dump_date": date,
                    }),
                )?;
                output.write_all(b",\"items\":[")?;
            }
            let mut first = true;
            scan(c, name, flag, |item| {
                if !item.priority.is_finite() || !item.timestamp.is_finite() {
                    return Err(Error::Invalid(
                        "nonfinite queue field cannot be exported as portable JSON".into(),
                    ));
                }
                if format == Format::Json && !first {
                    output.write_all(b",")?;
                }
                first = false;
                serde_json::to_writer(&mut output, &decode(item, parse)?)?;
                if format == Format::JsonLines {
                    output.write_all(b"\n")?;
                }
                Ok(())
            })?;
            if format == Format::Json {
                output.write_all(b"]}")?;
            }
            output.flush()?;
            Ok(output)
        })
        .await
    }

    /// Parse before acquiring a writer. The entire resulting batch is atomic.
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
            read_queue_items(format, input, &flag, |item: ImportItem| {
                check_cancel(&flag)?;
                items.push((item.priority, serde_json::to_string(&item.data)?));
                Ok(())
            })?;
            Ok(items)
        })
        .await?;
        self.load_raw(strategy, items).await
    }

    /// Apply host-decoded entries atomically. Input timestamps are discarded.
    /// 2.5's `clear` carried no event and each item reached the decorated
    /// `put`, so an import publishes one `put` per entry and nothing on
    /// overwrite. All rows stay in this transaction.
    pub async fn load_raw(&self, strategy: LoadStrategy, items: Vec<(f64, String)>) -> Result<()> {
        let topic = self.topic();
        let notices = if topic.active() {
            (0..items.len())
                .filter_map(|_| topic.event("put", || Some(json!({}))))
                .collect()
        } else {
            Vec::new()
        };
        self.operate_notify(notices, move |c, name, flag| {
            if strategy == LoadStrategy::Overwrite {
                clear(c, name)?;
            }
            for (priority, data) in items {
                check_cancel(flag)?;
                insert(c, name, priority, &data)?;
            }
            Ok(())
        })
        .await
    }
}

#[derive(Deserialize)]
struct ImportItem {
    #[serde(deserialize_with = "crate::deserialize_json_value")]
    data: Value,
    priority: f64,
}

fn typed<T: DeserializeOwned>(raw: &str) -> Result<T> {
    Ok(serde_json::from_str(raw)?)
}

fn parse(raw: &str) -> Result<Value> {
    Ok(parse_json(raw)?)
}

fn decode<T>(
    item: QueueItem<String>,
    decode_data: impl FnOnce(&str) -> Result<T>,
) -> Result<QueueItem<T>> {
    Ok(QueueItem {
        priority: item.priority,
        timestamp: item.timestamp,
        data: decode_data(&item.data)?,
    })
}

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, QueueItem<String>)> {
    Ok((
        row.get(0)?,
        QueueItem {
            priority: row.get(1)?,
            timestamp: row.get(2)?,
            data: row.get(3)?,
        },
    ))
}

fn scan(
    c: &Connection,
    name: &str,
    flag: &AtomicBool,
    mut visit: impl FnMut(QueueItem<String>) -> Result<()>,
) -> Result<()> {
    let mut statement = c.prepare_cached(ORDERED)?;
    let mut rows = statement.query([name])?;
    while let Some(row) = rows.next()? {
        check_cancel(flag)?;
        visit(read_row(row)?.1)?;
    }
    Ok(())
}

fn count(c: &Connection, name: &str) -> Result<u64> {
    Ok(c.query_row(
        "SELECT count(*) FROM __beaver_priority_queues__ WHERE queue_name COLLATE BINARY=?",
        [name],
        |row| row.get::<_, i64>(0),
    )? as u64)
}

fn clear(c: &Connection, name: &str) -> Result<()> {
    c.execute(
        "DELETE FROM __beaver_priority_queues__ WHERE queue_name COLLATE BINARY=?",
        [name],
    )?;
    if count(c, name)? != 0 {
        return Err(Error::Invalid("queue clear left rows behind".into()));
    }
    Ok(())
}

fn insert(c: &Connection, name: &str, priority: f64, data: &str) -> Result<()> {
    let timestamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|error| Error::Invalid(error.to_string()))?
        .as_secs_f64();
    if c.prepare_cached(INSERT)?
        .execute(params![name, priority, timestamp, data])?
        != 1
    {
        return Err(Error::Invalid("queue item was not inserted".into()));
    }
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "queue_coverage_tests.rs"]
mod coverage_tests;
