use super::*;
use std::io::{self, Cursor};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

mod storage;

type WebResult<T> = std::result::Result<T, JsValue>;

fn error(e: Error) -> JsValue {
    if matches!(e, Error::ListIndex(_)) {
        let exception = js_sys::RangeError::new(&e.to_string());
        let _ = js_sys::Reflect::set(&exception, &"code".into(), &"LIST_INDEX".into());
        return exception.into();
    }
    let code = match &e {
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
            // The decoder validates host JSON before the engine deletes the
            // row. Nonfinite SQLite priority or timestamp fields are outside
            // portable JSON and are reported after the committed dequeue.
            let item = self.0.get_with(block, timeout, queue_data).await?;
            queue_json(item)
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
