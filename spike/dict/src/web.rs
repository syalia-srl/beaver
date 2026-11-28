use super::*;
use sqlite_wasm_vfs::sahpool::{OpfsSAHPoolCfg, install};
use std::io::{self, Cursor};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

type WebResult<T> = std::result::Result<T, JsValue>;

fn error(e: Error) -> JsValue {
    let code = match &e {
        Error::Missing(_) => "MISSING_KEY",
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
    futures_lite::future::or(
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
    )
    .await
    .map_err(error)
}

#[wasm_bindgen]
pub async fn install_opfs() -> WebResult<()> {
    install::<sqlite_wasm_rs::WasmOsCallback>(&OpfsSAHPoolCfg::default(), true)
        .await
        .map_err(|e| error(Error::Worker(e.to_string())))?;
    Ok(())
}

#[wasm_bindgen]
pub struct Db(Database);

#[wasm_bindgen]
pub async fn open_db(path: String, timeout_ms: u32) -> WebResult<Db> {
    Ok(Db(Database::open_with_timeout(path, duration(timeout_ms))
        .await
        .map_err(error)?))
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

    pub fn dict(&self, name: &str) -> Dict {
        Dict(self.0.dict(name))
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
    pub fn dict(&self, name: &str) -> Dict {
        Dict(self.0.dict(name))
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
        Ok(Tx(self.0.nested().await.map_err(error)?))
    }

    pub async fn finish(&self, commit: bool) -> WebResult<()> {
        self.0.finish(commit).await.map_err(error)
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
                "set" => dict.set(&key, serde_json::from_str(&input)?, ttl).await?,
                "get" => return portable_json(dict.get(&key).await?),
                "fetch" => {
                    return portable_json(dict.fetch(&key, serde_json::from_str(&input)?).await?);
                }
                "pop" => {
                    // The client always supplies a transaction-scoped dictionary.
                    // Check an existing value before the engine can delete it.
                    let fallback = serde_json::from_str(&input)?;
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
                "batch" => dict.set_batch(serde_json::from_str(&input)?).await?,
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
                let token = &bytes[start..index];
                // serde_json with arbitrary_precision interprets this object
                // property as a number instead of keeping the original value.
                if (token.contains(&b'$') || token.contains(&b'\\'))
                    && bytes[index..].iter().find(|b| !b.is_ascii_whitespace()) == Some(&b':')
                    && serde_json::from_slice::<String>(token)
                        .is_ok_and(|key| key == "$serde_json::private::Number")
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "the engine reserves the $serde_json::private::Number property",
                    ));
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
