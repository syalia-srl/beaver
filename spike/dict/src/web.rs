use super::*;
use std::io::{self, Cursor};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

mod sql;
mod storage;

type WebResult<T> = std::result::Result<T, JsValue>;

fn error(e: Error) -> JsValue {
    if matches!(e, Error::ListIndex(_)) {
        let exception = js_sys::RangeError::new(&e.to_string());
        let _ = js_sys::Reflect::set(&exception, &"code".into(), &"LIST_INDEX".into());
        return exception.into();
    }
    let kind = match &e {
        Error::SqlCursorFailed(cause) | Error::SqlDrainFailed(cause) => cause.as_ref(),
        other => other,
    };
    let code = match kind {
        Error::SqlSpoolLimit(_) => "SQL_SPOOL_LIMIT",
        Error::SqlSpoolRecovery(_) => "SQL_SPOOL_RECOVERY_REQUIRED",
        Error::Missing(_) => "MISSING_KEY",
        Error::QueueEmpty => "QUEUE_EMPTY",
        Error::QueueTimeout => "QUEUE_TIMEOUT",
        Error::Invalid(_) | Error::InvalidTtl | Error::Json(_) | Error::ReservedNamespace(_) => {
            "INVALID_DATA"
        }
        Error::Io(e) if e.kind() == io::ErrorKind::InvalidData => "INVALID_DATA",
        Error::UnsupportedSchema(_) | Error::LegacySchema(_) => "UNSUPPORTED_SCHEMA",
        Error::CredentialsRequired => "CREDENTIALS_REQUIRED",
        Error::IncorrectCredentials => "INCORRECT_CREDENTIALS",
        Error::SecurityMetadata => "SECURITY_METADATA",
        Error::PlaintextDictionary => "PLAINTEXT_DICTIONARY",
        Error::Ciphertext => "INVALID_CIPHERTEXT",
        Error::LockTimeout => "LOCK_TIMEOUT",
        Error::SessionClosed => "SESSION_CLOSED",
        Error::BusClosed => "BUS_CLOSED",
        Error::SqlDenied(_) => "SQL_DENIED",
        Error::ReadOnly => "READ_ONLY",
        Error::Cancelled => "CANCELLED",
        _ => "STORAGE_ERROR",
    };
    let exception = js_sys::Error::new(&e.to_string());
    exception.set_name("BeaverError");
    let _ = js_sys::Reflect::set(&exception, &"code".into(), &code.into());
    exception.into()
}

async fn cancellable<T>(
    cancel: js_sys::Promise,
    signal: JsValue,
    operation: impl Future<Output = Result<T>>,
) -> WebResult<T> {
    let mut operation = std::pin::pin!(operation);
    let aborted = JsValue::from_str("aborted");
    storage::sqlite(futures_lite::future::or(
        async {
            let _ = JsFuture::from(cancel).await;
            Err(Error::Cancelled)
        },
        std::future::poll_fn(|cx| {
            let stopped = js_sys::Reflect::get(&signal, &aborted)
                .ok()
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            if stopped {
                std::task::Poll::Ready(Err(Error::Cancelled))
            } else {
                operation.as_mut().poll(cx)
            }
        }),
    ))
    .await
    .map_err(error)
}

#[wasm_bindgen]
pub async fn install_opfs() -> WebResult<()> {
    storage::install_opfs().await
}

#[wasm_bindgen]
pub struct Db(Database);

#[wasm_bindgen]
pub async fn open_db(path: String, timeout_ms: u32) -> WebResult<Db> {
    Ok(Db(storage::open(path, duration(timeout_ms)).await?))
}

fn duration(ms: u32) -> Duration {
    Duration::from_millis(ms.into())
}

#[wasm_bindgen]
impl Db {
    pub async fn session(
        &self,
        write: bool,
        timeout_ms: Option<u32>,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<Tx> {
        cancellable(cancel, signal, async {
            let session = match timeout_ms {
                Some(ms) => {
                    self.0
                        .session_with_timeout(Some(write), duration(ms))
                        .await?
                }
                None => self.0.session(Some(write)).await?,
            };
            Ok(Tx(session))
        })
        .await
    }

    pub fn list(&self, name: &str) -> WebList {
        WebList(self.0.list(name))
    }

    pub fn dict(&self, name: &str) -> Dict {
        Dict(self.0.dict(name))
    }

    pub fn queue(&self, name: &str) -> WebResult<WebQueue> {
        self.0.queue(name).map(WebQueue).map_err(error)
    }

    pub fn blob(&self, name: &str) -> WebResult<WebBlob> {
        self.0.blob(name).map(WebBlob).map_err(error)
    }

    pub fn docs(&self, name: &str) -> WebResult<WebDocs> {
        self.0.docs(name).map(WebDocs).map_err(error)
    }

    pub fn sketch(
        &self,
        name: &str,
        capacity: Option<f64>,
        membership: Option<f64>,
        count: Option<f64>,
        encoding: String,
        flush_every: Option<f64>,
    ) -> WebResult<WebSketch> {
        let options = sketch_options(capacity, membership, count, encoding, flush_every)?;
        self.0.sketch(name, options).map(WebSketch).map_err(error)
    }

    pub fn vectors(
        &self,
        name: &str,
        dim: Option<f64>,
        metric: Option<String>,
        exact_bytes: Option<f64>,
    ) -> WebResult<WebVectors> {
        let options = vector_options(dim, metric, exact_bytes)?;
        let collection = if options.explicit {
            self.0.vectors_with(name, options)
        } else {
            self.0.vectors(name)
        };
        collection.map(WebVectors).map_err(error)
    }

    pub fn log(&self, name: &str, indexed: Vec<String>) -> WebResult<WebLog> {
        let log = if indexed.is_empty() {
            self.0.log(name)
        } else {
            self.0.indexed_log(name, indexed)
        };
        log.map(WebLog).map_err(error)
    }

    pub async fn encrypted_dict(
        &self,
        name: String,
        secret: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<Dict> {
        let secret = zeroize::Zeroizing::new(secret);
        cancellable(cancel, signal, async {
            Ok(Dict(
                self.0.encrypted_dict(&name, secret.to_string()).await?,
            ))
        })
        .await
    }
}

#[wasm_bindgen]
pub struct Tx(Session);

#[wasm_bindgen]
impl Tx {
    pub fn list(&self, name: &str) -> WebList {
        WebList(self.0.list(name))
    }

    pub fn dict(&self, name: &str) -> Dict {
        Dict(self.0.dict(name))
    }

    pub fn queue(&self, name: &str) -> WebResult<WebQueue> {
        self.0.queue(name).map(WebQueue).map_err(error)
    }

    pub fn blob(&self, name: &str) -> WebResult<WebBlob> {
        self.0.blob(name).map(WebBlob).map_err(error)
    }

    pub fn docs(&self, name: &str) -> WebResult<WebDocs> {
        self.0.docs(name).map(WebDocs).map_err(error)
    }

    pub fn sketch(
        &self,
        name: &str,
        capacity: Option<f64>,
        membership: Option<f64>,
        count: Option<f64>,
        encoding: String,
        flush_every: Option<f64>,
    ) -> WebResult<WebSketch> {
        let options = sketch_options(capacity, membership, count, encoding, flush_every)?;
        self.0.sketch(name, options).map(WebSketch).map_err(error)
    }

    pub fn vectors(
        &self,
        name: &str,
        dim: Option<f64>,
        metric: Option<String>,
        exact_bytes: Option<f64>,
    ) -> WebResult<WebVectors> {
        let options = vector_options(dim, metric, exact_bytes)?;
        let collection = if options.explicit {
            self.0.vectors_with(name, options)
        } else {
            self.0.vectors(name)
        };
        collection.map(WebVectors).map_err(error)
    }

    pub async fn encrypted_dict(
        &self,
        name: String,
        secret: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<Dict> {
        let secret = zeroize::Zeroizing::new(secret);
        cancellable(cancel, signal, async {
            Ok(Dict(
                self.0.encrypted_dict(&name, secret.to_string()).await?,
            ))
        })
        .await
    }

    pub fn log(&self, name: &str, indexed: Vec<String>) -> WebResult<WebLog> {
        let log = if indexed.is_empty() {
            self.0.log(name)
        } else {
            self.0.indexed_log(name, indexed)
        };
        log.map(WebLog).map_err(error)
    }

    pub async fn nested(&self) -> WebResult<Tx> {
        Ok(Tx(storage::sqlite(self.0.nested()).await.map_err(error)?))
    }

    pub async fn finish(&self, commit: bool) -> WebResult<()> {
        storage::sqlite(self.0.finish(commit)).await.map_err(error)
    }
}

#[wasm_bindgen]
pub struct Dict(Dictionary);

#[wasm_bindgen]
impl Dict {
    pub fn in_session(&self, tx: &Tx) -> Dict {
        Dict(self.0.in_session(&tx.0))
    }

    pub async fn call(
        &self,
        op: String,
        key: String,
        input: String,
        ttl: Option<f64>,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<String> {
        cancellable(cancel, signal, async {
            validate_portable_json(input.as_bytes())?;
            let dict = &self.0;
            match op.as_str() {
                "set" => dict.set(&key, crate::parse_json(&input)?, ttl).await?,
                "get" => return portable_json(dict.get(&key).await?),
                "fetch" => {
                    return portable_json(dict.fetch(&key, crate::parse_json(&input)?).await?);
                }
                "pop" => {
                    // The client always supplies a transaction-scoped dictionary.
                    // Check an existing value before the engine can delete it.
                    let fallback = crate::parse_json(&input)?;
                    match dict.get(&key).await {
                        Ok(value) => {
                            portable_json(value)?;
                        }
                        Err(Error::Missing(_)) => {}
                        Err(error) => return Err(error),
                    }
                    return portable_json(dict.pop(&key, fallback).await?);
                }
                "delete" => dict.delete(&key).await?,
                "contains" => return portable_json(dict.contains(&key).await?),
                "count" => return portable_json(dict.count().await?),
                "clear" => dict.clear().await?,
                "batch" => {
                    dict.set_batch(crate::json::batch_entries(serde_json::from_str(&input)?))
                        .await?
                }
                _ => return Err(Error::Invalid("unknown dictionary operation".into())),
            }
            Ok("null".into())
        })
        .await
    }

    pub async fn page(
        &self,
        keys_only: bool,
        after: Option<String>,
        size: u16,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<String> {
        cancellable(cancel, signal, async {
            let size = PageSize::new(size)?;
            if keys_only {
                portable_json(self.0.keys_page(after.as_deref(), size).await?)
            } else {
                portable_json(self.0.items_page(after.as_deref(), size).await?)
            }
        })
        .await
    }

    pub async fn load(
        &self,
        input: Vec<u8>,
        jsonl: bool,
        overwrite: bool,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        cancellable(cancel, signal, async {
            std::str::from_utf8(&input)
                .map_err(|_| Error::Invalid("input must be UTF-8".into()))?;
            validate_portable_json(&input)?;
            let strategy = if overwrite {
                LoadStrategy::Overwrite
            } else {
                LoadStrategy::Append
            };
            self.0
                .import(format(jsonl), strategy, Cursor::new(input))
                .await
        })
        .await
    }

    pub async fn dump(
        &self,
        jsonl: bool,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<Vec<u8>> {
        cancellable(
            cancel,
            signal,
            self.0.export_staged(format(jsonl), BufferOutput::default()),
        )
        .await
    }
}

#[wasm_bindgen]
pub struct WebList(List);

#[wasm_bindgen]
impl WebList {
    pub async fn call(
        &self,
        op: String,
        index: i64,
        input: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<Option<String>> {
        cancellable(cancel, signal, async {
            let list = &self.0;
            let value = || web_list_value(&input);
            match op.as_str() {
                "get" => return Ok(Some(portable_json(list.get(index).await?)?)),
                "count" => return Ok(Some(portable_json(list.count().await?)?)),
                "contains" => return Ok(Some(portable_json(list.contains(value()?).await?)?)),
                "set" => list.set(index, value()?).await?,
                "delete" => list.delete(index).await?,
                "push" => list.push(value()?).await?,
                "prepend" => list.prepend(value()?).await?,
                "insert" => list.insert(index, value()?).await?,
                "clear" => list.clear().await?,
                _ => return Err(Error::Invalid("unknown list operation".into())),
            }
            Ok(None)
        })
        .await
    }

    pub async fn slice(
        &self,
        start: Option<i64>,
        stop: Option<i64>,
        step: i64,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<String> {
        cancellable(cancel, signal, async {
            portable_json(self.0.get_slice(ListSlice { start, stop, step }).await?)
        })
        .await
    }

    pub async fn batch(
        &self,
        pushes: Vec<String>,
        prepends: Vec<String>,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        cancellable(cancel, signal, async {
            let values = |group: Vec<String>| {
                group
                    .iter()
                    .map(|text| web_list_value(text))
                    .collect::<Result<Vec<_>>>()
            };
            self.0.write_batch(values(pushes)?, values(prepends)?).await
        })
        .await
    }

    pub async fn load(
        &self,
        input: Vec<u8>,
        jsonl: bool,
        overwrite: bool,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        cancellable(cancel, signal, async {
            visit_list_input(&input, jsonl, |_| Ok(()))?;
            let strategy = if overwrite {
                LoadStrategy::Overwrite
            } else {
                LoadStrategy::Append
            };
            self.0
                .load(format(jsonl), strategy, Cursor::new(input))
                .await
        })
        .await
    }

    pub async fn dump(
        &self,
        jsonl: bool,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<Vec<u8>> {
        cancellable(
            cancel,
            signal,
            self.0.dump_staged(format(jsonl), BufferOutput::default()),
        )
        .await
    }
}

#[wasm_bindgen]
pub struct WebQueue(Queue);

#[wasm_bindgen]
impl WebQueue {
    pub async fn put(
        &self,
        data: String,
        priority: f64,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        cancellable(cancel, signal, async {
            let data = queue_data(&data)?;
            if !priority.is_finite() {
                return Err(Error::Invalid("priority must be finite".into()));
            }
            self.0.put_raw(data, priority).await
        })
        .await
    }

    pub async fn peek(
        &self,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<Option<String>> {
        cancellable(cancel, signal, async {
            self.0.peek_raw().await?.map(queue_json).transpose()
        })
        .await
    }

    pub async fn get(
        &self,
        block: bool,
        timeout_ms: Option<f64>,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<String> {
        cancellable(cancel, signal, async {
            let timeout = if block {
                queue_timeout(timeout_ms)?
            } else {
                None
            };
            // Convert the whole item, SQLite fields and data, before the
            // engine deletes it. A legacy row with a nonfinite field or data
            // outside portable JSON fails here with the row intact.
            self.0.get_mapped(block, timeout, queue_json).await
        })
        .await
    }

    pub async fn count(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<f64> {
        cancellable(cancel, signal, async { Ok(self.0.count().await? as f64) }).await
    }

    pub async fn clear(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<()> {
        cancellable(cancel, signal, self.0.clear()).await
    }

    pub async fn snapshot(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<String> {
        cancellable(cancel, signal, async {
            let items = self.0.snapshot_raw().await?;
            Ok(format!(
                "[{}]",
                items
                    .into_iter()
                    .map(queue_json)
                    .collect::<Result<Vec<_>>>()?
                    .join(",")
            ))
        })
        .await
    }

    pub async fn load(
        &self,
        input: Vec<u8>,
        jsonl: bool,
        overwrite: bool,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        cancellable(cancel, signal, async {
            std::str::from_utf8(&input)
                .map_err(|_| Error::Invalid("input must be UTF-8".into()))?;
            validate_portable_json(&input)?;
            let strategy = if overwrite {
                LoadStrategy::Overwrite
            } else {
                LoadStrategy::Append
            };
            self.0
                .load(format(jsonl), strategy, Cursor::new(input))
                .await
        })
        .await
    }

    pub async fn dump(
        &self,
        jsonl: bool,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<Vec<u8>> {
        cancellable(cancel, signal, async {
            let output = self.0.dump(format(jsonl), BufferOutput::default()).await?;
            crate::format::publish(output).await
        })
        .await
    }
}

#[wasm_bindgen]
pub struct WebBlob(Blob);

#[wasm_bindgen]
impl WebBlob {
    pub async fn put(
        &self,
        key: String,
        data: Vec<u8>,
        metadata: Option<String>,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        cancellable(cancel, signal, async {
            let metadata = metadata.map(|text| blob_metadata(&text)).transpose()?;
            self.0.put_raw(key, data, metadata).await
        })
        .await
    }

    pub async fn get(
        &self,
        key: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<Vec<u8>> {
        cancellable(cancel, signal, async { self.0.get(&key).await }).await
    }

    pub async fn fetch(
        &self,
        key: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<JsValue> {
        let item = cancellable(cancel, signal, async { self.0.fetch_raw(&key).await }).await?;
        blob_record(item)
    }

    pub async fn set(
        &self,
        key: String,
        data: Vec<u8>,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        cancellable(cancel, signal, async { self.0.set_raw(key, data).await }).await
    }

    pub async fn put_many(
        &self,
        rows: js_sys::Array,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        let mut items = Vec::with_capacity(rows.length() as usize);
        for row in rows.iter() {
            let row = js_sys::Array::from(&row);
            let key = row
                .get(0)
                .as_string()
                .ok_or_else(|| error(Error::Invalid("blob key must be a string".into())))?;
            let data = js_sys::Uint8Array::new(&row.get(1)).to_vec();
            let metadata = row.get(2).as_string();
            items.push((key, data, metadata));
        }
        let blob = self.0.clone();
        cancellable(cancel, signal, async move {
            blob.load_raw(LoadStrategy::Append, items).await
        })
        .await
    }

    pub async fn delete(
        &self,
        key: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        cancellable(cancel, signal, async { self.0.delete(&key).await }).await
    }

    pub async fn count(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<f64> {
        cancellable(cancel, signal, async { Ok(self.0.count().await? as f64) }).await
    }

    pub async fn contains(
        &self,
        key: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<bool> {
        cancellable(cancel, signal, async { self.0.contains(&key).await }).await
    }

    pub async fn clear(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<()> {
        cancellable(cancel, signal, self.0.clear()).await
    }

    pub async fn keys(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<Vec<String>> {
        cancellable(cancel, signal, async { self.0.keys().await }).await
    }

    pub async fn items(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<JsValue> {
        cancellable(cancel, signal, async {
            let array = js_sys::Array::new();
            for (key, data) in self.0.items().await? {
                let pair = js_sys::Array::new();
                pair.push(&JsValue::from_str(&key));
                pair.push(&js_sys::Uint8Array::from(data.as_slice()));
                array.push(&pair);
            }
            Ok(array.into())
        })
        .await
    }

    pub async fn dump(
        &self,
        jsonl: bool,
        payload: bool,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<Vec<u8>> {
        cancellable(cancel, signal, async {
            let output = self
                .0
                .dump(format(jsonl), payload, BufferOutput::default())
                .await?;
            crate::format::publish(output).await
        })
        .await
    }

    pub async fn load(
        &self,
        input: Vec<u8>,
        jsonl: bool,
        overwrite: bool,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        cancellable(cancel, signal, async {
            std::str::from_utf8(&input)
                .map_err(|_| Error::Invalid("input must be UTF-8".into()))?;
            let strategy = if overwrite {
                LoadStrategy::Overwrite
            } else {
                LoadStrategy::Append
            };
            self.0
                .load(format(jsonl), strategy, Cursor::new(input))
                .await
        })
        .await
    }
}

#[wasm_bindgen]
pub struct WebDocs(Docs);

#[wasm_bindgen]
impl WebDocs {
    pub async fn index(
        &self,
        id: Option<String>,
        body: String,
        fts: bool,
        fuzzy: bool,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<String> {
        cancellable(cancel, signal, async {
            validate_portable_json(body.as_bytes())?;
            let id = id.unwrap_or_default();
            self.0.index_raw(id.clone(), body, fts, fuzzy).await?;
            Ok(id)
        })
        .await
    }

    pub async fn index_many(
        &self,
        rows: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        let docs = self.0.clone();
        cancellable(cancel, signal, async move {
            let items: Vec<(String, String, bool, bool)> = serde_json::from_str(&rows)?;
            for (_, body, _, _) in &items {
                validate_portable_json(body.as_bytes())?;
            }
            docs.index_many_raw(items).await
        })
        .await
    }

    pub async fn get(
        &self,
        id: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<JsValue> {
        let doc = cancellable(cancel, signal, async { self.0.get_raw(&id).await }).await?;
        doc_record(doc)
    }

    pub async fn get_many(
        &self,
        ids: Vec<String>,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<JsValue> {
        let docs = cancellable(cancel, signal, async { self.0.get_many_raw(ids).await }).await?;
        doc_records(docs)
    }

    pub async fn drop(
        &self,
        id: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        cancellable(cancel, signal, async { self.0.drop(&id).await }).await
    }

    pub async fn search(
        &self,
        fts: Option<String>,
        on: Vec<String>,
        fuzzy: Option<String>,
        filters: String,
        sort: String,
        limit: Option<f64>,
        offset: Option<f64>,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<JsValue> {
        let filters = parse_filters(&filters).map_err(error)?;
        let sort = doc_sort(&sort).map_err(error)?;
        let limit = doc_page_value(limit).map_err(error)?;
        let offset = doc_page_value(offset).map_err(error)?;
        let rows = cancellable(cancel, signal, async {
            self.0
                .query_raw(DocQuery {
                    fts,
                    on,
                    fuzzy,
                    filters,
                    sort,
                    limit,
                    offset,
                })
                .await
        })
        .await?;
        scored_records(rows)
    }

    pub async fn count(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<f64> {
        cancellable(cancel, signal, async { Ok(self.0.count().await? as f64) }).await
    }

    pub async fn clear(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<()> {
        cancellable(cancel, signal, self.0.clear()).await
    }

    pub async fn snapshot(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<JsValue> {
        let docs = cancellable(cancel, signal, async { self.0.snapshot_raw().await }).await?;
        doc_records(docs)
    }

    pub async fn dump(
        &self,
        jsonl: bool,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<Vec<u8>> {
        cancellable(cancel, signal, async {
            let output = self.0.dump(format(jsonl), BufferOutput::default()).await?;
            crate::format::publish(output).await
        })
        .await
    }

    pub async fn load(
        &self,
        input: Vec<u8>,
        jsonl: bool,
        overwrite: bool,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        cancellable(cancel, signal, async {
            std::str::from_utf8(&input)
                .map_err(|_| Error::Invalid("input must be UTF-8".into()))?;
            validate_portable_json(&input)?;
            let strategy = if overwrite {
                LoadStrategy::Overwrite
            } else {
                LoadStrategy::Append
            };
            self.0
                .load(format(jsonl), strategy, Cursor::new(input))
                .await
        })
        .await
    }
}

fn doc_record(doc: Doc) -> WebResult<JsValue> {
    let object = js_sys::Object::new();
    js_sys::Reflect::set(&object, &"id".into(), &doc.id.into())?;
    js_sys::Reflect::set(&object, &"body".into(), &doc.body.into())?;
    Ok(object.into())
}

fn doc_records(docs: Vec<Doc>) -> WebResult<JsValue> {
    let array = js_sys::Array::new();
    for doc in docs {
        array.push(&doc_record(doc)?);
    }
    Ok(array.into())
}

fn scored_records(rows: Vec<ScoredDoc>) -> WebResult<JsValue> {
    let array = js_sys::Array::new();
    for row in rows {
        let object = js_sys::Object::new();
        let score = match row.score {
            Some(score) if score.is_finite() => score.into(),
            Some(_) => {
                let exception = js_sys::Error::new("document score must be finite");
                exception.set_name("BeaverError");
                let _ = js_sys::Reflect::set(&exception, &"code".into(), &"INVALID_DATA".into());
                return Err(exception.into());
            }
            None => JsValue::NULL,
        };
        js_sys::Reflect::set(&object, &"id".into(), &row.id.into())?;
        js_sys::Reflect::set(&object, &"body".into(), &row.body.into())?;
        js_sys::Reflect::set(&object, &"score".into(), &score)?;
        array.push(&object);
    }
    Ok(array.into())
}

fn doc_page_value(value: Option<f64>) -> Result<Option<i64>> {
    const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
    let Some(value) = value else {
        return Ok(None);
    };
    if !value.is_finite() || value.fract() != 0.0 || value.abs() > MAX_SAFE {
        return Err(Error::Invalid(
            "document limit and offset must be safe integers".into(),
        ));
    }
    Ok(Some(value as i64))
}

fn doc_sort(sort: &str) -> Result<Vec<(String, Order)>> {
    serde_json::from_str::<Vec<(String, String)>>(sort)?
        .into_iter()
        .map(|(field, order)| Ok((field, Order::parse(&order)?)))
        .collect()
}

fn vector_options(
    dim: Option<f64>,
    metric: Option<String>,
    exact_bytes: Option<f64>,
) -> WebResult<VectorOptions> {
    let mut options = VectorOptions::default();
    if let Some(dim) = dim {
        if !dim.is_finite() || dim <= 0.0 || dim.fract() != 0.0 {
            return Err(error(Error::Invalid(
                "vector dim must be a positive integer".into(),
            )));
        }
        options.dim = Some(dim as usize);
    }
    if let Some(metric) = metric.as_deref() {
        options.metric = Metric::parse(metric).map_err(error)?;
    }
    if let Some(exact_bytes) = exact_bytes {
        if !exact_bytes.is_finite() || exact_bytes < 0.0 || exact_bytes.fract() != 0.0 {
            return Err(error(Error::Invalid(
                "vector exact_bytes must be a nonnegative integer".into(),
            )));
        }
        options.exact_bytes = exact_bytes as usize;
    }
    options.explicit = dim.is_some() || metric.is_some() || exact_bytes.is_some();
    Ok(options)
}

fn vector_count(value: f64, label: &str) -> Result<usize> {
    if !value.is_finite() || value < 1.0 || value.fract() != 0.0 || value > 1_000_000.0 {
        return Err(Error::Invalid(format!(
            "vector {label} must be a positive integer"
        )));
    }
    Ok(value as usize)
}

fn metadata_value(text: Option<String>) -> serde_json::Value {
    match text {
        Some(text) => serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)),
        None => serde_json::Value::Null,
    }
}

fn sketch_options(
    capacity: Option<f64>,
    membership: Option<f64>,
    count: Option<f64>,
    encoding: String,
    flush_every: Option<f64>,
) -> WebResult<SketchOptions> {
    let mut options = SketchOptions::default();
    options.explicit = capacity.is_some() || membership.is_some() || count.is_some();
    if membership.is_some() || count.is_some() {
        options.membership = membership;
        options.count = count;
    }
    if let Some(capacity) = sketch_size(capacity, "capacity").map_err(error)? {
        options.capacity = capacity;
    }
    match encoding.as_str() {
        "raw" => {}
        "json" => options.encoding = crate::sketch_format::ENCODING_JSON,
        other => {
            return Err(error(Error::Invalid(format!(
                "unknown sketch encoding {other:?}: use raw or json"
            ))));
        }
    }
    if let Some(addends) = sketch_size(flush_every, "flush_every").map_err(error)? {
        options.flush_every = addends.max(1);
    }
    Ok(options)
}

fn sketch_size(value: Option<f64>, label: &str) -> Result<Option<u64>> {
    const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
    let Some(value) = value else {
        return Ok(None);
    };
    if !value.is_finite() || value < 0.0 || value.fract() != 0.0 || value > MAX_SAFE {
        return Err(Error::Invalid(format!(
            "sketch {label} must be a nonnegative safe integer"
        )));
    }
    Ok(Some(value as u64))
}

#[wasm_bindgen]
pub struct WebSketch(SketchStore);

#[wasm_bindgen]
impl WebSketch {
    pub async fn add(
        &self,
        item: Vec<u8>,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        let sketch = self.0.clone();
        cancellable(cancel, signal, async move { sketch.add(&item).await }).await
    }

    pub async fn add_many(
        &self,
        items: js_sys::Array,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        let items: Vec<Vec<u8>> = items
            .iter()
            .map(|item| js_sys::Uint8Array::new(&item).to_vec())
            .collect();
        let sketch = self.0.clone();
        cancellable(cancel, signal, async move { sketch.add_many(&items).await }).await
    }

    pub async fn contains(
        &self,
        item: Vec<u8>,
        cached: bool,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<bool> {
        let sketch = self.0.clone();
        cancellable(cancel, signal, async move {
            sketch.contains(&item, cached).await
        })
        .await
    }

    pub async fn contains_many(
        &self,
        items: js_sys::Array,
        cached: bool,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<JsValue> {
        let items: Vec<Vec<u8>> = items
            .iter()
            .map(|item| js_sys::Uint8Array::new(&item).to_vec())
            .collect();
        let sketch = self.0.clone();
        cancellable(cancel, signal, async move {
            let found = sketch.contains_many(&items, cached).await?;
            let array = js_sys::Array::new();
            for value in found {
                array.push(&JsValue::from_bool(value));
            }
            Ok(array.into())
        })
        .await
    }

    pub async fn count(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<f64> {
        let sketch = self.0.clone();
        cancellable(
            cancel,
            signal,
            async move { Ok(sketch.count().await? as f64) },
        )
        .await
    }

    pub async fn stats(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<String> {
        let sketch = self.0.clone();
        cancellable(cancel, signal, async move {
            let stats = sketch.stats().await?;
            Ok(serde_json::json!({
                "exists": stats.exists,
                "bytes": stats.bytes,
                "pending": stats.pending,
                "revision": stats.revision,
                "saturated": stats.saturated,
                "capacity": stats.capacity,
                "membership_error": stats.membership_error,
                "count_error": stats.count_error,
                "encoding": stats.encoding,
                "bits": stats.bits,
                "probes": stats.probes,
                "fill": stats.fill,
                "false_positive_rate": stats.false_positive_rate,
                "precision": stats.precision,
                "registers": stats.registers,
                "estimate": stats.estimate,
            })
            .to_string())
        })
        .await
    }

    pub async fn merge(
        &self,
        other: &WebSketch,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        let sketch = self.0.clone();
        let other = other.0.clone();
        cancellable(cancel, signal, async move { sketch.merge(&other).await }).await
    }

    pub async fn flush(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<()> {
        let sketch = self.0.clone();
        cancellable(cancel, signal, async move { sketch.flush().await }).await
    }

    pub async fn clear(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<()> {
        let sketch = self.0.clone();
        cancellable(cancel, signal, async move { sketch.clear().await }).await
    }

    pub async fn bytes(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<Vec<u8>> {
        let sketch = self.0.clone();
        cancellable(cancel, signal, async move { sketch.bytes().await }).await
    }
}

#[wasm_bindgen]
pub struct WebVectors(Vectors);

#[wasm_bindgen]
impl WebVectors {
    pub async fn set(
        &self,
        id: String,
        vector: Vec<f32>,
        metadata: Option<String>,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        let collection = self.0.clone();
        cancellable(cancel, signal, async move {
            collection.set_with(&id, vector, metadata).await
        })
        .await
    }

    pub async fn get(
        &self,
        id: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<String> {
        let collection = self.0.clone();
        cancellable(cancel, signal, async move {
            let item = collection.fetch(&id).await?;
            Ok(serde_json::json!({
                "id": item.id,
                "vector": item.vector,
                "metadata": metadata_value(item.metadata),
                "score": item.score,
            })
            .to_string())
        })
        .await
    }

    pub async fn delete(
        &self,
        id: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        let collection = self.0.clone();
        cancellable(cancel, signal, async move { collection.delete(&id).await }).await
    }

    pub async fn count(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<f64> {
        let collection = self.0.clone();
        cancellable(cancel, signal, async move {
            Ok(collection.count().await? as f64)
        })
        .await
    }

    pub async fn clear(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<()> {
        let collection = self.0.clone();
        cancellable(cancel, signal, async move { collection.clear().await }).await
    }

    pub async fn near(
        &self,
        query: Vec<f32>,
        k: f64,
        recall: Option<f32>,
        exact: bool,
        candidate_ids: Option<Vec<String>>,
        filters: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<String> {
        let collection = self.0.clone();
        cancellable(cancel, signal, async move {
            let k = vector_count(k, "k")?;
            let mut options = if exact {
                Near::exact(k)
            } else if let Some(recall) = recall {
                Near::recall(k, recall)
            } else {
                Near::k(k)
            };
            options.candidate_ids = candidate_ids;
            options.filters = parse_filters(&filters)?;
            let found = collection.near(query, options).await?;
            let hits = found
                .hits
                .into_iter()
                .map(|hit| {
                    serde_json::json!({
                        "id": hit.id,
                        "distance": hit.distance,
                        "score": hit.score,
                        "vector": hit.vector,
                        "metadata": metadata_value(hit.metadata),
                    })
                })
                .collect::<Vec<_>>();
            Ok(serde_json::json!({
                "hits": hits,
                "stats": {
                    "exact": found.stats.exact,
                    "ef": found.stats.ef,
                    "visited": found.stats.visited,
                    "recall": found.stats.recall_estimate,
                    "saturated": found.stats.saturated,
                    "filter_walk": found.stats.filter_walk,
                    "millis": found.stats.millis,
                },
            })
            .to_string())
        })
        .await
    }

    pub async fn calibrate(
        &self,
        k: f64,
        samples: f64,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<String> {
        let collection = self.0.clone();
        cancellable(cancel, signal, async move {
            let curve = collection
                .calibrate(vector_count(k, "k")?, vector_count(samples, "samples")?)
                .await?;
            let points = curve
                .points
                .into_iter()
                .map(|point| {
                    serde_json::json!({
                        "ef": point.ef,
                        "recall": point.recall,
                        "sd": point.sd,
                        "p95_us": point.p95_us,
                        "samples": point.samples,
                    })
                })
                .collect::<Vec<_>>();
            Ok(serde_json::json!({
                "k": curve.k,
                "samples": curve.samples,
                "points": points,
                "millis": curve.millis,
            })
            .to_string())
        })
        .await
    }

    pub async fn create_index(
        &self,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<String> {
        let collection = self.0.clone();
        cancellable(cancel, signal, async move {
            let report = collection.create_index().await?;
            Ok(serde_json::json!({
                "nodes": report.nodes,
                "scale": report.scale,
                "millis": report.millis,
            })
            .to_string())
        })
        .await
    }

    pub async fn rebuild(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<String> {
        let collection = self.0.clone();
        cancellable(cancel, signal, async move {
            let report = collection.rebuild().await?;
            Ok(serde_json::json!({
                "nodes": report.nodes,
                "scale": report.scale,
                "millis": report.millis,
            })
            .to_string())
        })
        .await
    }

    pub async fn config(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<String> {
        let collection = self.0.clone();
        cancellable(cancel, signal, async move {
            let config = collection.config().await?;
            Ok(serde_json::json!({
                "dim": config.dim,
                "metric": config.metric.as_str(),
                "m": config.m,
                "ef_construction": config.ef_construction,
                "exact_bytes": config.exact_bytes,
            })
            .to_string())
        })
        .await
    }

    pub async fn stats(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<String> {
        let collection = self.0.clone();
        cancellable(cancel, signal, async move {
            let stats = collection.stats().await?;
            Ok(serde_json::json!({
                "collection": stats.collection,
                "dim": stats.dim,
                "metric": stats.metric,
                "count": stats.count,
                "tier": stats.tier,
                "exact_bytes": stats.exact_bytes,
                "indexed": stats.indexed,
                "tombstones": stats.tombstones,
                "legacy_lsh": stats.legacy_lsh,
                "arena_bytes": stats.arena_bytes,
                "calibrated": stats.calibrated,
                "stale": stats.stale,
            })
            .to_string())
        })
        .await
    }
}

#[wasm_bindgen]
pub struct WebLog(Log);

#[wasm_bindgen]
impl WebLog {
    pub async fn append(
        &self,
        data: String,
        timestamp: Option<f64>,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        cancellable(cancel, signal, async {
            validate_portable_json(data.as_bytes())?;
            self.0.append_raw(data, timestamp).await
        })
        .await
    }

    pub async fn append_batch(
        &self,
        entries: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        cancellable(cancel, signal, async {
            // Each entry is [host JSON text, timestamp or null] in input order.
            let entries: Vec<(String, Option<f64>)> = serde_json::from_str(&entries)?;
            for (raw, _) in &entries {
                validate_portable_json(raw.as_bytes())?;
            }
            let entries = entries
                .into_iter()
                .map(|(raw, timestamp)| (timestamp, raw))
                .collect();
            self.0.append_batch_raw(entries).await
        })
        .await
    }

    pub async fn range(
        &self,
        start: Option<f64>,
        end: Option<f64>,
        limit: Option<f64>,
        offset: Option<f64>,
        order: String,
        filters: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<String> {
        cancellable(cancel, signal, async {
            let query = LogRange {
                start,
                end,
                limit: log_count(limit)?,
                offset: log_count(offset)?,
                order: Order::parse(&order)?,
                filters: parse_filters(&filters)?,
            };
            log_items(self.0.range_raw(query).await?)
        })
        .await
    }

    pub async fn indexes(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<String> {
        cancellable(cancel, signal, async {
            let rows = self
                .0
                .indexes()
                .await?
                .into_iter()
                .map(|index| {
                    Ok(format!(
                        "{{\"field\":{},\"declared\":{},\"complete\":{},\"rows\":{}}}",
                        serde_json::to_string(&index.field)?,
                        index.declared,
                        index.complete,
                        index.rows
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(format!("[{}]", rows.join(",")))
        })
        .await
    }

    pub async fn explain(
        &self,
        filters: String,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<String> {
        cancellable(cancel, signal, async {
            let plan = self.0.explain(&parse_filters(&filters)?).await?;
            Ok(serde_json::to_string(&serde_json::json!({
                "indexed": plan.indexed,
                "scanned": plan.scanned,
                "estimatedRows": plan.estimated_rows,
            }))?)
        })
        .await
    }

    pub async fn reindex(
        &self,
        fields: Vec<String>,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<f64> {
        cancellable(cancel, signal, async {
            let fields = if fields.is_empty() {
                None
            } else {
                Some(fields)
            };
            Ok(self.0.reindex(fields).await? as f64)
        })
        .await
    }

    pub async fn count(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<f64> {
        cancellable(cancel, signal, async { Ok(self.0.count().await? as f64) }).await
    }

    pub async fn clear(&self, cancel: js_sys::Promise, signal: JsValue) -> WebResult<()> {
        cancellable(cancel, signal, self.0.clear()).await
    }

    pub async fn load(
        &self,
        input: Vec<u8>,
        jsonl: bool,
        overwrite: bool,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<()> {
        cancellable(cancel, signal, async {
            std::str::from_utf8(&input)
                .map_err(|_| Error::Invalid("input must be UTF-8".into()))?;
            validate_portable_json(&input)?;
            let strategy = if overwrite {
                LoadStrategy::Overwrite
            } else {
                LoadStrategy::Append
            };
            self.0
                .load(format(jsonl), strategy, Cursor::new(input))
                .await
        })
        .await
    }

    pub async fn dump(
        &self,
        jsonl: bool,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<Vec<u8>> {
        cancellable(
            cancel,
            signal,
            self.0.export_staged(format(jsonl), BufferOutput::default()),
        )
        .await
    }

    pub fn live(&self, poll_ms: f64) -> WebResult<WebLogCursor> {
        let interval = log_interval(poll_ms).map_err(error)?;
        let cursor = self.0.live(interval);
        let stop = cursor.token();
        Ok(WebLogCursor {
            cursor: std::sync::Arc::new(async_lock::Mutex::new(cursor)),
            stop,
        })
    }
}

#[wasm_bindgen]
pub struct WebLogCursor {
    cursor: std::sync::Arc<async_lock::Mutex<LogCursor>>,
    stop: CancelToken,
}

#[wasm_bindgen]
impl WebLogCursor {
    /// Wait for the next entry after the boundary fixed on the first call.
    pub async fn next(
        &self,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<Option<String>> {
        let cursor = self.cursor.clone();
        cancellable(cancel, signal, async move {
            let mut cursor = cursor.lock().await;
            match cursor.next_raw().await? {
                Some(item) => Ok(Some(log_item(item)?)),
                None => Ok(None),
            }
        })
        .await
    }

    pub fn cancel(&self) {
        self.stop.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.stop.is_cancelled()
    }
}

fn parse_filters(filters: &str) -> Result<Vec<Filter>> {
    #[derive(serde::Deserialize)]
    struct WebFilter {
        path: String,
        operator: String,
        value: serde_json::Value,
    }
    serde_json::from_str::<Vec<WebFilter>>(filters)?
        .into_iter()
        .map(|filter| {
            Ok(Filter {
                path: filter.path,
                operator: Operator::parse(&filter.operator)?,
                value: filter.value,
            })
        })
        .collect()
}

// A count crosses the JS boundary as a number, so it must be a nonnegative
// integer no larger than the largest integer a JS Number holds exactly.
fn log_count(count: Option<f64>) -> Result<Option<u64>> {
    const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
    let Some(value) = count else {
        return Ok(None);
    };
    if !value.is_finite() || value < 0.0 || value.fract() != 0.0 || value > MAX_SAFE {
        return Err(Error::Invalid(
            "log limit and offset must be nonnegative safe integers".into(),
        ));
    }
    Ok(Some(value as u64))
}

fn log_interval(poll_ms: f64) -> Result<Duration> {
    if !poll_ms.is_finite() || poll_ms < 0.0 {
        return Err(Error::Invalid(
            "poll interval must be a non-negative duration".into(),
        ));
    }
    Duration::try_from_secs_f64(poll_ms / 1000.0)
        .map_err(|_| Error::Invalid("poll interval is too large".into()))
}

// Entries cross as {timestamp, data} with the stored text kept as a JSON
// string, so the host decodes it exactly as range_raw would return it.
fn log_items(items: Vec<LogItem<String>>) -> Result<String> {
    let rows = items
        .into_iter()
        .map(log_item)
        .collect::<Result<Vec<_>>>()?;
    Ok(format!("[{}]", rows.join(",")))
}

fn log_item(item: LogItem<String>) -> Result<String> {
    if !item.timestamp.is_finite() {
        return Err(Error::Invalid("log timestamp must be finite".into()));
    }
    Ok(format!(
        "{{\"timestamp\":{},\"data\":{}}}",
        serde_json::to_string(&item.timestamp)?,
        serde_json::to_string(&item.data)?
    ))
}

// Store the host's metadata text verbatim after checking it is one portable
// JSON value. The engine keeps the text; every reader parses it.
fn blob_metadata(text: &str) -> Result<String> {
    validate_portable_json(text.as_bytes())?;
    crate::parse_json(text)?;
    Ok(text.to_owned())
}

// Render one blob for JavaScript: the key, the bytes as a Uint8Array, and the
// metadata as its JSON text, which the client parses.
fn blob_record(item: BlobItem) -> WebResult<JsValue> {
    let object = js_sys::Object::new();
    js_sys::Reflect::set(&object, &"key".into(), &item.key.into())?;
    js_sys::Reflect::set(
        &object,
        &"data".into(),
        &js_sys::Uint8Array::from(item.data.as_slice()).into(),
    )?;
    let metadata = match item.metadata {
        Some(text) => JsValue::from_str(&text),
        None => JsValue::NULL,
    };
    js_sys::Reflect::set(&object, &"metadata".into(), &metadata)?;
    Ok(object.into())
}

// Store the host's text verbatim after checking it is one portable value.
fn queue_data(text: &str) -> Result<String> {
    validate_portable_json(text.as_bytes())?;
    crate::parse_json(text)?;
    Ok(text.to_owned())
}

fn queue_json(item: QueueItem<String>) -> Result<String> {
    let data = queue_data(&item.data)?;
    if !item.priority.is_finite() || !item.timestamp.is_finite() {
        return Err(Error::Invalid("queue item fields must be finite".into()));
    }
    Ok(format!(
        "{{\"priority\":{},\"timestamp\":{},\"data\":{}}}",
        serde_json::to_string(&item.priority)?,
        serde_json::to_string(&item.timestamp)?,
        data
    ))
}

fn queue_timeout(timeout_ms: Option<f64>) -> Result<Option<Duration>> {
    let Some(millis) = timeout_ms else {
        return Ok(None);
    };
    if !millis.is_finite() || !(0.0..=4_294_967_295.0).contains(&millis) {
        return Err(Error::Invalid(
            "timeoutMs is outside the queue timeout range".into(),
        ));
    }
    Ok(Some(Duration::from_secs_f64(millis / 1000.0)))
}

fn web_list_value(text: &str) -> Result<serde_json::Value> {
    validate_portable_json(text.as_bytes())?;
    Ok(crate::parse_list_json(text)?)
}

fn visit_list_input(
    input: &[u8],
    jsonl: bool,
    mut visit: impl FnMut(serde_json::Value) -> Result<()>,
) -> Result<()> {
    std::str::from_utf8(input).map_err(|_| Error::Invalid("input must be UTF-8".into()))?;
    crate::format::read_items(
        format(jsonl),
        Cursor::new(input),
        &std::sync::atomic::AtomicBool::new(false),
        |crate::json::ListJsonValue(value)| {
            portable_json(&value)?;
            visit(value)
        },
    )
}

#[wasm_bindgen]
pub fn inspect_list_input(input: &[u8], jsonl: bool) -> WebResult<String> {
    fn inspect(input: &[u8], jsonl: bool) -> Result<String> {
        let mut values = Vec::new();
        visit_list_input(input, jsonl, |value| {
            values.push(value);
            Ok(())
        })?;
        Ok(serde_json::to_string(&values)?)
    }
    inspect(input, jsonl).map_err(error)
}

fn format(jsonl: bool) -> Format {
    if jsonl {
        Format::JsonLines
    } else {
        Format::Json
    }
}

fn portable_json(value: impl serde::Serialize) -> Result<String> {
    let text = serde_json::to_string(&value)?;
    validate_portable_json(text.as_bytes())?;
    Ok(text)
}

// Check number tokens before JS can round them. JSON structure and record
// validation belong to the engine parser, including duplicate items fields.
fn validate_portable_json(bytes: &[u8]) -> io::Result<()> {
    const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
    let mut index = 0;
    while index < bytes.len() {
        let start = index;
        index += 1;
        match bytes[start] {
            b'"' => {
                while let Some(&byte) = bytes.get(index) {
                    index += 1;
                    match byte {
                        b'"' => break,
                        b'\\' if index < bytes.len() => index += 1,
                        _ => {}
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                while bytes.get(index).is_some_and(|byte| {
                    matches!(byte, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
                }) {
                    index += 1;
                }
                let number = std::str::from_utf8(&bytes[start..index]).unwrap();
                if let Ok(n) = number.parse::<f64>() {
                    if !n.is_finite() || (n.fract() == 0.0 && n.abs() > MAX_SAFE) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "number is outside the portable JavaScript JSON domain",
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Default)]
struct BufferOutput(Vec<u8>);

impl io::Write for BufferOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl StagedOutput for BufferOutput {
    type Published = Vec<u8>;

    fn publish(self) -> io::Result<Vec<u8>> {
        validate_portable_json(&self.0)?;
        Ok(self.0)
    }
}
