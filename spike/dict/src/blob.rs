use crate::{
    Database, Error, Format, LoadStrategy, Result, Session, check_cancel,
    events::{self, AutoEvent},
    operation::Owner,
    work,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    io::{BufRead, Write},
    sync::atomic::AtomicBool,
};

#[derive(Clone)]
pub struct Blob {
    owner: Owner,
    name: String,
}

/// One stored blob as the released client returns it. `metadata` is the raw
/// JSON text stored in the row; the host parses it so a hand-written row that
/// is not JSON fails at the client that reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct BlobItem {
    pub key: String,
    pub data: Vec<u8>,
    pub metadata: Option<String>,
}

impl Database {
    pub fn blob(&self, name: &str) -> Result<Blob> {
        Blob::new(Owner::Database(self.clone()), name)
    }
}

impl Session {
    pub fn blob(&self, name: &str) -> Result<Blob> {
        Blob::new(Owner::Session(self.borrowed()), name)
    }
}

const ROW: &str = "SELECT data, metadata FROM __beaver_blobs__
                   WHERE store_name COLLATE BINARY=? AND key COLLATE BINARY=?";
const INSERT: &str = "INSERT OR REPLACE INTO __beaver_blobs__
                      (store_name, key, data, metadata) VALUES (?,?,?,?)";
const KEYED: &str = "SELECT key FROM __beaver_blobs__
                     WHERE store_name COLLATE BINARY=? ORDER BY rowid";
const SNAPSHOT: &str = "SELECT key, data, metadata FROM __beaver_blobs__
                        WHERE store_name COLLATE BINARY=? ORDER BY rowid";

impl Blob {
    fn new(owner: Owner, name: &str) -> Result<Self> {
        if name.is_empty() {
            return Err(Error::Invalid("blob store name must be nonempty".into()));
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
        events::topic(&self.owner.database(), "blob", &self.name)
    }

    /// Store the payload verbatim. The engine does not inspect the metadata
    /// text; the host is responsible for writing valid JSON, as in 2.5.
    pub async fn put_raw(
        &self,
        key: String,
        data: Vec<u8>,
        metadata: Option<String>,
    ) -> Result<()> {
        let notices = self
            .topic()
            .event("put", || Some(json!({"key": &key})))
            .into_iter()
            .collect();
        self.operate_notify(notices, move |c, name, _| {
            insert(c, name, &key, &data, metadata.as_deref())
        })
        .await
    }

    pub async fn get(&self, key: &str) -> Result<Vec<u8>> {
        self.fetch_raw(key).await.map(|item| item.data)
    }

    pub async fn fetch_raw(&self, key: &str) -> Result<BlobItem> {
        let wanted = key.to_owned();
        self.operate(false, move |c, name, _| {
            c.query_row(ROW, params![name, wanted], |row| {
                Ok(BlobItem {
                    key: wanted.clone(),
                    data: row.get(0)?,
                    metadata: row.get(1)?,
                })
            })
            .optional()?
            .ok_or_else(|| Error::Missing(wanted.clone()))
        })
        .await
    }

    /// Alias for `put_raw` without metadata, matching the released `set`.
    /// 2.5's `set` called `put`, so one call publishes `put` and then `set`;
    /// both rows stay in this one transaction.
    pub async fn set_raw(&self, key: String, data: Vec<u8>) -> Result<()> {
        let topic = self.topic();
        let notices = [("put", &key), ("set", &key)]
            .into_iter()
            .filter_map(|(event, key)| topic.event(event, || Some(json!({"key": key}))))
            .collect();
        self.operate_notify(notices, move |c, name, _| {
            insert(c, name, &key, &data, None)
        })
        .await
    }

    pub async fn delete(&self, key: &str) -> Result<()> {
        let wanted = key.to_owned();
        let notices = self
            .topic()
            .event("del", || Some(json!({"key": key})))
            .into_iter()
            .collect();
        self.operate_notify(notices, move |c, name, _| {
            if c.execute(
                "DELETE FROM __beaver_blobs__
                 WHERE store_name COLLATE BINARY=? AND key COLLATE BINARY=?",
                params![name, wanted],
            )? == 0
            {
                return Err(Error::Missing(wanted));
            }
            Ok(())
        })
        .await
    }

    pub async fn count(&self) -> Result<u64> {
        self.operate(false, |c, name, _| count(c, name)).await
    }

    pub async fn contains(&self, key: &str) -> Result<bool> {
        let wanted = key.to_owned();
        self.operate(false, move |c, name, _| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM __beaver_blobs__
                 WHERE store_name COLLATE BINARY=? AND key COLLATE BINARY=?)",
                params![name, wanted],
                |row| row.get(0),
            )?)
        })
        .await
    }

    pub async fn clear(&self) -> Result<()> {
        let notices = self.topic().event("clear", || Some(json!({}))).into_iter().collect();
        self.operate_notify(notices, |c, name, _| clear(c, name))
            .await
    }

    /// Capture the keys in insertion order before yielding control.
    pub async fn keys(&self) -> Result<Vec<String>> {
        self.operate(false, |c, name, flag| {
            let mut keys = Vec::new();
            scan_keys(c, name, flag, |key| {
                keys.push(key);
                Ok(())
            })?;
            Ok(keys)
        })
        .await
    }

    /// Capture keys and payloads in insertion order before yielding control.
    pub async fn items(&self) -> Result<Vec<(String, Vec<u8>)>> {
        self.operate(false, |c, name, flag| {
            let mut items = Vec::new();
            scan_rows(c, name, flag, |key, data, _| {
                items.push((key, data));
                Ok(())
            })?;
            Ok(items)
        })
        .await
    }

    /// Capture the whole store, metadata included, for an atomic dump.
    pub async fn snapshot_raw(&self) -> Result<Vec<(String, Vec<u8>, Option<String>)>> {
        self.operate(false, |c, name, flag| {
            let mut rows = Vec::new();
            scan_rows(c, name, flag, |key, data, metadata| {
                rows.push((key, data, metadata));
                Ok(())
            })?;
            Ok(rows)
        })
        .await
    }

    /// Write the released JSON envelope or one item per JSONL line. JSONL
    /// always carries the payload because a metadata-only stream cannot be
    /// restored.
    pub async fn dump<W: Write + Send + 'static>(
        &self,
        format: Format,
        payload: bool,
        mut output: W,
    ) -> Result<W> {
        let payload = payload || format == Format::JsonLines;
        self.operate(false, move |c, name, flag| {
            if format == Format::Json {
                output.write_all(b"{\"metadata\":")?;
                serde_json::to_writer(
                    &mut output,
                    &json!({"type": "BlobStore", "name": name, "count": count(c, name)?}),
                )?;
                output.write_all(b",\"items\":[")?;
            }
            let mut first = true;
            scan_rows(c, name, flag, |key, data, metadata| {
                let metadata = match metadata {
                    Some(text) => Some(serde_json::from_str::<Value>(&text)?),
                    None => None,
                };
                if format == Format::Json && !first {
                    output.write_all(b",")?;
                }
                first = false;
                serde_json::to_writer(
                    &mut output,
                    &json!({
                        "key": key,
                        "metadata": metadata,
                        "size": data.len(),
                        "payload": payload.then(|| STANDARD.encode(&data)),
                    }),
                )?;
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

    /// Parse and decode the whole document before acquiring a writer, then
    /// apply it in one transaction.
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

    /// Apply host-decoded entries atomically, keeping insertion order.
    /// 2.5 reached the decorated `clear` and `put` per item, so a successful
    /// import publishes `clear` on overwrite and one `put` per entry, all in
    /// this transaction.
    pub async fn load_raw(
        &self,
        strategy: LoadStrategy,
        items: Vec<(String, Vec<u8>, Option<String>)>,
    ) -> Result<()> {
        let topic = self.topic();
        let mut notices = Vec::new();
        if topic.active() {
            if strategy == LoadStrategy::Overwrite {
                notices.extend(topic.event("clear", || Some(json!({}))));
            }
            for (key, _, _) in &items {
                notices.extend(topic.event("put", || Some(json!({"key": key}))));
            }
        }
        self.operate_notify(notices, move |c, name, flag| {
            if strategy == LoadStrategy::Overwrite {
                clear(c, name)?;
            }
            for (key, data, metadata) in items {
                check_cancel(flag)?;
                insert(c, name, &key, &data, metadata.as_deref())?;
            }
            Ok(())
        })
        .await
    }

    /// Apply buffered writes atomically without automatic events. 2.5's
    /// `.batched()` scope used `executemany` directly, so it is the raw batch
    /// path and must stay silent even though `load_raw` now emits.
    pub async fn write_batch_raw(
        &self,
        items: Vec<(String, Vec<u8>, Option<String>)>,
    ) -> Result<()> {
        self.operate(true, move |c, name, flag| {
            for (key, data, metadata) in items {
                check_cancel(flag)?;
                insert(c, name, &key, &data, metadata.as_deref())?;
            }
            Ok(())
        })
        .await
    }
}

#[derive(Debug)]
struct Entry {
    key: String,
    metadata: Option<Value>,
    payload: Option<String>,
}

fn read_items<R: BufRead>(
    format: Format,
    mut input: R,
    flag: &AtomicBool,
    mut visit: impl FnMut((String, Vec<u8>, Option<String>)) -> Result<()>,
) -> Result<()> {
    match format {
        Format::Json => {
            let mut text = String::new();
            input.read_to_string(&mut text)?;
            check_cancel(flag)?;
            let document: Value = serde_json::from_str(&text)?;
            let object = document
                .as_object()
                .ok_or_else(|| Error::Invalid("blob dump must be an object".into()))?;
            let entries = match object.get("items") {
                None => &[][..],
                Some(Value::Array(items)) => items.as_slice(),
                Some(_) => {
                    return Err(Error::Invalid("blob dump requires an items array".into()));
                }
            };
            for value in entries {
                check_cancel(flag)?;
                visit(decode(entry(value)?)?)?;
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
                visit(decode(entry(&value)?)?)?;
            }
        }
    }
    Ok(())
}

fn entry(value: &Value) -> Result<Entry> {
    let object = value
        .as_object()
        .ok_or_else(|| Error::Invalid("blob entry must be an object".into()))?;
    let key = object
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Invalid("blob entry requires a string key".into()))?
        .to_owned();
    let payload = match object.get("payload") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(Error::Invalid(format!(
                "blob {key:?} payload must be a string"
            )));
        }
    };
    let metadata = object
        .get("metadata")
        .filter(|value| !value.is_null())
        .cloned();
    Ok(Entry {
        key,
        payload,
        metadata,
    })
}

fn decode(entry: Entry) -> Result<(String, Vec<u8>, Option<String>)> {
    let Some(payload) = entry.payload else {
        return Err(Error::Invalid(format!(
            "cannot load blob {:?}: dump has no payload",
            entry.key
        )));
    };
    let data = STANDARD
        .decode(payload.as_bytes())
        .map_err(|_| Error::Invalid(format!("blob {:?} payload is not base64", entry.key)))?;
    let metadata = match entry.metadata {
        Some(value) => Some(serde_json::to_string(&value)?),
        None => None,
    };
    Ok((entry.key, data, metadata))
}

fn scan_keys(
    c: &Connection,
    name: &str,
    flag: &AtomicBool,
    mut visit: impl FnMut(String) -> Result<()>,
) -> Result<()> {
    let mut statement = c.prepare_cached(KEYED)?;
    let mut rows = statement.query([name])?;
    while let Some(row) = rows.next()? {
        check_cancel(flag)?;
        visit(row.get(0)?)?;
    }
    Ok(())
}

fn scan_rows(
    c: &Connection,
    name: &str,
    flag: &AtomicBool,
    mut visit: impl FnMut(String, Vec<u8>, Option<String>) -> Result<()>,
) -> Result<()> {
    let mut statement = c.prepare_cached(SNAPSHOT)?;
    let mut rows = statement.query([name])?;
    while let Some(row) = rows.next()? {
        check_cancel(flag)?;
        visit(row.get(0)?, row.get(1)?, row.get(2)?)?;
    }
    Ok(())
}

fn count(c: &Connection, name: &str) -> Result<u64> {
    Ok(c.query_row(
        "SELECT count(*) FROM __beaver_blobs__ WHERE store_name COLLATE BINARY=?",
        [name],
        |row| row.get::<_, i64>(0),
    )? as u64)
}

fn clear(c: &Connection, name: &str) -> Result<()> {
    c.execute(
        "DELETE FROM __beaver_blobs__ WHERE store_name COLLATE BINARY=?",
        [name],
    )?;
    if count(c, name)? != 0 {
        return Err(Error::Invalid("blob clear left rows behind".into()));
    }
    Ok(())
}

fn insert(
    c: &Connection,
    name: &str,
    key: &str,
    data: &[u8],
    metadata: Option<&str>,
) -> Result<()> {
    if c.prepare_cached(INSERT)?
        .execute(params![name, key, data, metadata])?
        != 1
    {
        return Err(Error::Invalid("blob was not stored".into()));
    }
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "blob_coverage_tests.rs"]
mod coverage_tests;
