//! Async HTTP(S) client for the reviewed 3.0 collection wire surface.
//!
//! The client speaks exactly the operations in [`DICT_OPERATIONS`],
//! [`LIST_OPERATIONS`], [`QUEUE_OPERATIONS`], [`LOG_OPERATIONS`],
//! [`SKETCH_OPERATIONS`], [`BLOB_OPERATIONS`], [`DOCS_OPERATIONS`] and
//! [`VECTOR_OPERATIONS`] that the Python server mounts, and nothing else. It
//! never opens SQLite and never falls back to a local engine.
//!
//! The HTTP stack lives behind the `remote` feature and is unavailable on
//! `wasm32`, so the default crate, the Python extension and the browser build
//! keep their existing dependency sets.
//!
//! ```no_run
//! # async fn example() -> beaver_db::Result<()> {
//! use beaver_db::Client;
//! use serde_json::json;
//!
//! let client = Client::with_api_key("http://127.0.0.1:8000", "change-me")?;
//! let settings = client.dict("settings");
//! settings.set("theme", json!("dark"), None).await?;
//! assert_eq!(settings.get("theme").await?, json!("dark"));
//! # Ok(())
//! # }
//! ```

use crate::field_index::{Filter, Operator};
use crate::{
    BlobItem, ChannelMessage, Doc, Edge, Error, EventHandler, FieldIndex, Format, Hit, ItemPage,
    LoadStrategy, LogCursor, LogItem, Near, QueryPlan, QueueItem, Result, ScoredDoc, Search,
    SearchStats, SketchOptions, Subscription, VectorItem, is_system_name,
};
use base64::Engine as _;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderName, HeaderValue};
use reqwest::{Method, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::time::Duration;

/// One remote operation and how its arguments travel, mirroring the reviewed
/// Python registry in `beaver/api.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Operation {
    pub name: &'static str,
    pub method: &'static str,
    pub path: &'static str,
    pub path_fields: &'static [&'static str],
    pub body_fields: &'static [&'static str],
    pub query_fields: &'static [&'static str],
    pub int_fields: &'static [&'static str],
}

const fn op(
    name: &'static str,
    method: &'static str,
    path: &'static str,
    path_fields: &'static [&'static str],
    body_fields: &'static [&'static str],
    query_fields: &'static [&'static str],
    int_fields: &'static [&'static str],
) -> Operation {
    Operation {
        name,
        method,
        path,
        path_fields,
        body_fields,
        query_fields,
        int_fields,
    }
}

/// The eight dictionary operations.
pub const DICT_OPERATIONS: &[Operation] = &[
    op("clear", "POST", "/clear", &[], &[], &[], &[]),
    op("count", "GET", "/count", &[], &[], &[], &[]),
    op(
        "contains",
        "GET",
        "/{key}/contains",
        &["key"],
        &[],
        &[],
        &[],
    ),
    op("delete", "DELETE", "/{key}", &["key"], &[], &[], &[]),
    op(
        "fetch",
        "GET",
        "/{key}/fetch",
        &["key"],
        &[],
        &["default"],
        &[],
    ),
    op("get", "GET", "/{key}", &["key"], &[], &[], &[]),
    op(
        "pop",
        "POST",
        "/{key}/pop",
        &["key"],
        &["default"],
        &[],
        &[],
    ),
    op(
        "set",
        "PUT",
        "/{key}",
        &["key"],
        &["value", "ttl_seconds"],
        &[],
        &[],
    ),
];

/// The eleven list operations.
pub const LIST_OPERATIONS: &[Operation] = &[
    op("clear", "POST", "/clear", &[], &[], &[], &[]),
    op("contains", "GET", "/contains", &[], &[], &["value"], &[]),
    op("count", "GET", "/count", &[], &[], &[], &[]),
    op(
        "delete",
        "DELETE",
        "/item/{index}",
        &["index"],
        &[],
        &[],
        &["index"],
    ),
    op("deque", "POST", "/deque", &[], &[], &[], &[]),
    op(
        "get",
        "GET",
        "/item/{index}",
        &["index"],
        &[],
        &[],
        &["index"],
    ),
    op(
        "insert",
        "POST",
        "/insert/{index}",
        &["index"],
        &["value"],
        &[],
        &["index"],
    ),
    op("pop", "POST", "/pop", &[], &[], &[], &[]),
    op("prepend", "POST", "/prepend", &[], &["value"], &[], &[]),
    op("push", "POST", "/push", &[], &["value"], &[], &[]),
    op(
        "set",
        "PUT",
        "/item/{index}",
        &["index"],
        &["value"],
        &[],
        &["index"],
    ),
];

/// The five queue operations.
pub const QUEUE_OPERATIONS: &[Operation] = &[
    op("clear", "POST", "/clear", &[], &[], &[], &[]),
    op("count", "GET", "/count", &[], &[], &[], &[]),
    op("get", "POST", "/get", &[], &["block", "timeout"], &[], &[]),
    op("peek", "GET", "/peek", &[], &[], &[], &[]),
    op("put", "POST", "/put", &[], &["data", "priority"], &[], &[]),
];

/// The five log operations.
pub const LOG_OPERATIONS: &[Operation] = &[
    op("clear", "POST", "/clear", &[], &[], &[], &[]),
    op("count", "GET", "/count", &[], &[], &[], &[]),
    op("indexes", "GET", "/indexes", &[], &[], &[], &[]),
    op("log", "POST", "/log", &[], &["data", "timestamp"], &[], &[]),
    op(
        "range",
        "GET",
        "/range",
        &[],
        &[],
        &["start", "end", "limit"],
        &[],
    ),
];

/// The four sketch operations.
pub const SKETCH_OPERATIONS: &[Operation] = &[
    op("add", "POST", "/item/add", &[], &["item"], &[], &[]),
    op("clear", "POST", "/clear", &[], &[], &[], &[]),
    op(
        "contains",
        "GET",
        "/item/contains",
        &[],
        &[],
        &["item"],
        &[],
    ),
    op("count", "GET", "/count", &[], &[], &[], &[]),
];

/// The ten blob operations.
pub const BLOB_OPERATIONS: &[Operation] = &[
    op("clear", "POST", "/clear", &[], &[], &[], &[]),
    op("count", "GET", "/count", &[], &[], &[], &[]),
    op("keys", "GET", "/keys", &[], &[], &[], &[]),
    op("items", "GET", "/items", &[], &[], &[], &[]),
    op(
        "contains",
        "GET",
        "/{key}/contains",
        &["key"],
        &[],
        &[],
        &[],
    ),
    op("delete", "DELETE", "/{key}", &["key"], &[], &[], &[]),
    op("fetch", "GET", "/{key}/fetch", &["key"], &[], &[], &[]),
    op("get", "GET", "/{key}", &["key"], &[], &[], &[]),
    op(
        "put",
        "PUT",
        "/{key}",
        &["key"],
        &["data", "metadata"],
        &[],
        &[],
    ),
    op("set", "PUT", "/{key}/set", &["key"], &["data"], &[], &[]),
];

/// The seven document operations. `query()` is served by `search`.
pub const DOCS_OPERATIONS: &[Operation] = &[
    op("clear", "POST", "/clear", &[], &[], &[], &[]),
    op("count", "GET", "/count", &[], &[], &[], &[]),
    op("get_many", "POST", "/get_many", &[], &["ids"], &[], &[]),
    op(
        "index",
        "POST",
        "/index",
        &[],
        &["document", "id", "body", "fts", "fuzzy"],
        &[],
        &[],
    ),
    op(
        "search",
        "POST",
        "/search",
        &[],
        &[
            "query",
            "on",
            "fuzzy",
            "fuzzy_query",
            "filters",
            "sort",
            "limit",
            "offset",
        ],
        &[],
        &[],
    ),
    op("drop", "DELETE", "/{id}", &["id"], &[], &[], &[]),
    op("get", "GET", "/{id}", &["id"], &[], &[], &[]),
];

/// The six vector operations.
pub const VECTOR_OPERATIONS: &[Operation] = &[
    op("clear", "POST", "/clear", &[], &[], &[], &[]),
    op("count", "GET", "/count", &[], &[], &[], &[]),
    op(
        "near",
        "POST",
        "/near",
        &[],
        &["query", "k", "candidate_ids", "filters", "recall", "exact"],
        &[],
        &[],
    ),
    op("delete", "DELETE", "/{id}", &["id"], &[], &[], &[]),
    op("get", "GET", "/{id}", &["id"], &[], &[], &[]),
    op(
        "set",
        "PUT",
        "/{id}",
        &["id"],
        &["vector", "metadata"],
        &[],
        &[],
    ),
];

/// The 21 graph, channel, lock and event operations that decision C2 keeps
/// local. They have public client proxies but no route.
pub const C2_OPERATIONS: &[(&str, &str)] = &[
    ("graph", "link"),
    ("graph", "unlink"),
    ("graph", "linked"),
    ("graph", "get"),
    ("graph", "children"),
    ("graph", "parents"),
    ("graph", "edges"),
    ("graph", "count"),
    ("graph", "clear"),
    ("channel", "publish"),
    ("channel", "listen"),
    ("channel", "history"),
    ("channel", "clear"),
    ("channel", "count"),
    ("lock", "renew"),
    ("lock", "clear"),
    ("lock", "acquire"),
    ("lock", "release"),
    ("events", "attach"),
    ("events", "detach"),
    ("events", "emit"),
];

fn operation(table: &'static [Operation], name: &str) -> Result<&'static Operation> {
    table
        .iter()
        .find(|operation| operation.name == name)
        .ok_or_else(|| Error::Invalid(format!("unregistered remote operation: {name}")))
}

fn local_only(message: impl Into<String>) -> Error {
    Error::LocalOnly(message.into())
}

fn c2(manager: &str, operation: &str) -> Error {
    local_only(format!(
        "{manager}.{operation}() is only available on local databases \
         (process-local coordination, decision C2)"
    ))
}

fn dict_only(operation: &str, reason: &str) -> Error {
    local_only(format!(
        "dict.{operation}() is only available on local databases ({reason})"
    ))
}

fn list_only(operation: &str, reason: &str) -> Error {
    local_only(format!(
        "list.{operation}() is only available on local databases ({reason})"
    ))
}

fn queue_only(operation: &str, reason: &str) -> Error {
    local_only(format!(
        "queue.{operation}() is only available on local databases ({reason})"
    ))
}

fn log_only(operation: &str, reason: &str) -> Error {
    local_only(format!(
        "log.{operation}() is only available on local databases ({reason})"
    ))
}

fn blob_only(operation: &str, reason: &str) -> Error {
    local_only(format!(
        "blob.{operation}() is only available on local databases ({reason})"
    ))
}

fn docs_only(operation: &str, reason: &str) -> Error {
    local_only(format!(
        "docs.{operation}() is only available on local databases ({reason})"
    ))
}

fn nonempty(kind: &str, name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::Invalid(format!("{kind} name must be nonempty")));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct ErrorEnvelope {
    error: String,
    message: String,
    #[serde(default)]
    detail: Option<Value>,
}

#[derive(Clone)]
struct Transport {
    http: reqwest::Client,
    base: Url,
}

impl Transport {
    async fn call(
        &self,
        family: &str,
        table: &'static [Operation],
        operation_name: &str,
        name: &str,
        path_values: &[(&str, String)],
        query: &[(&str, Value)],
        body: Option<Value>,
        secret: Option<&str>,
    ) -> Result<Value> {
        let operation = operation(table, operation_name)?;
        let mut segments = vec![family.to_owned(), name.to_owned()];
        for part in operation.path.split('/').filter(|part| !part.is_empty()) {
            if let Some(field) = part
                .strip_prefix('{')
                .and_then(|value| value.strip_suffix('}'))
            {
                let value = path_values
                    .iter()
                    .find(|(key, _)| *key == field)
                    .map(|(_, value)| value.clone())
                    .ok_or_else(|| {
                        Error::Invalid(format!("{} requires a {field} path value", operation.name))
                    })?;
                segments.push(value);
            } else {
                segments.push(part.to_owned());
            }
        }

        let mut url = self.base.clone();
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|_| Error::Invalid("base URL cannot be a base".into()))?;
            path.pop_if_empty();
            for segment in &segments {
                path.push(segment);
            }
        }
        {
            let mut pairs = url.query_pairs_mut();
            for (field, value) in query {
                let encoded = serde_json::to_string(value)?;
                pairs.append_pair(field, &encoded);
            }
        }

        let method = Method::from_bytes(operation.method.as_bytes())
            .map_err(|_| Error::Invalid(format!("invalid method {}", operation.method)))?;
        let mut request = self
            .http
            .request(method.clone(), url)
            .header(ACCEPT, "application/json");
        if let Some(secret) = secret {
            let value = HeaderValue::from_str(secret)
                .map_err(|_| Error::Invalid("dictionary secret is not a header value".into()))?;
            request = request.header(HeaderName::from_static("x-beaver-secret"), value);
        }
        if method != Method::GET && method != Method::DELETE {
            request = request.json(&body.unwrap_or_else(|| json!({})));
        }

        let response = request
            .send()
            .await
            .map_err(|error| Error::Http(error.to_string()))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|error| Error::Http(error.to_string()))?;
        if !status.is_success() {
            if let Ok(envelope) = serde_json::from_slice::<ErrorEnvelope>(&bytes) {
                return Err(Error::Remote {
                    status: status.as_u16(),
                    error: envelope.error,
                    message: envelope.message,
                    detail: envelope.detail,
                });
            }
            return Err(Error::Remote {
                status: status.as_u16(),
                error: "HTTP".to_owned(),
                message: String::from_utf8_lossy(&bytes).into_owned(),
                detail: None,
            });
        }
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes).map_err(Error::from)
    }
}

/// Builder for [`Client`]. The default timeout is 30 seconds, matching the
/// released Python client.
pub struct ClientBuilder {
    base_url: String,
    api_key: Option<String>,
    timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
}

impl ClientBuilder {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: None,
            timeout: Some(Duration::from_secs(30)),
            connect_timeout: None,
        }
    }

    /// Send `Authorization: Bearer <key>` on every request. An empty key is
    /// treated as absent, as the released client does.
    pub fn api_key(mut self, key: impl Into<String>) -> Self {
        let key = key.into();
        self.api_key = (!key.is_empty()).then_some(key);
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Remove the total request timeout, for a caller that intentionally
    /// blocks on a queue `get` without a deadline.
    pub fn no_timeout(mut self) -> Self {
        self.timeout = None;
        self
    }

    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    pub fn build(self) -> Result<Client> {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(api_key) = &self.api_key {
            let value = HeaderValue::from_str(&format!("Bearer {api_key}"))
                .map_err(|_| Error::Invalid("API key is not a header value".into()))?;
            headers.insert(AUTHORIZATION, value);
        }
        let mut builder = reqwest::Client::builder().default_headers(headers);
        if let Some(timeout) = self.timeout {
            builder = builder.timeout(timeout);
        }
        if let Some(timeout) = self.connect_timeout {
            builder = builder.connect_timeout(timeout);
        }
        let http = builder
            .build()
            .map_err(|error| Error::Http(error.to_string()))?;
        let base = Url::parse(&self.base_url)
            .map_err(|error| Error::Invalid(format!("invalid base URL: {error}")))?;
        Ok(Client {
            transport: Transport { http, base },
        })
    }
}

/// Async client for one Beaver 3.0 server.
///
/// A `Client` clones cheaply and shares one connection pool. Dropping a request
/// future cancels that request; the pool remains usable for the next call.
#[derive(Clone)]
pub struct Client {
    transport: Transport,
}

impl Client {
    pub fn new(base_url: impl Into<String>) -> Result<Self> {
        ClientBuilder::new(base_url).build()
    }

    pub fn with_api_key(base_url: impl Into<String>, api_key: impl Into<String>) -> Result<Self> {
        ClientBuilder::new(base_url).api_key(api_key).build()
    }

    pub fn builder(base_url: impl Into<String>) -> ClientBuilder {
        ClientBuilder::new(base_url)
    }

    pub fn dict(&self, name: &str) -> RemoteDict {
        RemoteDict {
            transport: self.transport.clone(),
            name: name.to_owned(),
            secret: None,
        }
    }

    /// A dictionary whose secret travels in `X-Beaver-Secret`, never in a URL.
    pub fn encrypted_dict(&self, name: &str, secret: impl Into<String>) -> RemoteDict {
        RemoteDict {
            transport: self.transport.clone(),
            name: name.to_owned(),
            secret: Some(secret.into()),
        }
    }

    pub fn list(&self, name: &str) -> RemoteList {
        RemoteList {
            transport: self.transport.clone(),
            name: name.to_owned(),
        }
    }

    pub fn queue(&self, name: &str) -> Result<RemoteQueue> {
        nonempty("queue", name)?;
        Ok(RemoteQueue {
            transport: self.transport.clone(),
            name: name.to_owned(),
        })
    }

    pub fn log(&self, name: &str) -> Result<RemoteLog> {
        nonempty("log", name)?;
        Ok(RemoteLog {
            transport: self.transport.clone(),
            name: name.to_owned(),
        })
    }

    pub fn blob(&self, name: &str) -> Result<RemoteBlob> {
        nonempty("blob store", name)?;
        Ok(RemoteBlob {
            transport: self.transport.clone(),
            name: name.to_owned(),
        })
    }

    pub fn docs(&self, name: &str) -> Result<RemoteDocs> {
        nonempty("document collection", name)?;
        Ok(RemoteDocs {
            transport: self.transport.clone(),
            name: name.to_owned(),
        })
    }

    pub fn vectors(&self, name: &str) -> Result<RemoteVectors> {
        nonempty("vector collection", name)?;
        Ok(RemoteVectors {
            transport: self.transport.clone(),
            name: name.to_owned(),
            dim: None,
            metric: None,
            exact_bytes: None,
        })
    }

    /// Open a vector collection with the shape the caller names. The server
    /// receives `dim`, `metric` and `exact_bytes` on every request and refuses
    /// a stored collection with another shape.
    pub fn vectors_with(&self, name: &str, options: crate::VectorOptions) -> Result<RemoteVectors> {
        nonempty("vector collection", name)?;
        Ok(RemoteVectors {
            transport: self.transport.clone(),
            name: name.to_owned(),
            dim: options.dim,
            metric: Some(options.metric.as_str().to_owned()),
            exact_bytes: Some(options.exact_bytes),
        })
    }

    /// A sketch whose capacity and error rate travel as query parameters on
    /// every call, as the released protocol does.
    pub fn sketch(&self, name: &str, options: SketchOptions) -> Result<RemoteSketch> {
        nonempty("sketch", name)?;
        let membership = options.membership;
        let count = options.count;
        let error_rate = match (membership, count) {
            (Some(membership), Some(count)) if (membership - count).abs() <= f64::EPSILON => {
                membership
            }
            (None, None) => 0.01,
            _ => {
                return Err(Error::Invalid(
                    "the remote sketch carries one error_rate for membership and count".into(),
                ));
            }
        };
        if !options.is_raw() {
            return Err(Error::Invalid(
                "the reviewed sketch wire only opens raw-encoded sketches".into(),
            ));
        }
        Ok(RemoteSketch {
            transport: self.transport.clone(),
            name: name.to_owned(),
            capacity: options.capacity,
            error_rate,
        })
    }

    // --- decision C2: public factories, typed local-only refusals ---

    pub fn graph(&self, name: &str) -> Result<RemoteGraph> {
        nonempty("graph", name)?;
        Ok(RemoteGraph {
            name: name.to_owned(),
        })
    }

    pub fn channel(&self, name: &str) -> Result<RemoteChannel> {
        nonempty("channel", name)?;
        Ok(RemoteChannel {
            name: name.to_owned(),
        })
    }

    pub fn lock(&self, name: &str) -> Result<RemoteLock> {
        self.lock_with(name, crate::LockOptions::default())
    }

    pub fn lock_with(&self, name: &str, options: crate::LockOptions) -> Result<RemoteLock> {
        nonempty("lock", name)?;
        Ok(RemoteLock {
            name: name.to_owned(),
            options,
        })
    }

    pub fn events(&self, topic: &str) -> Result<RemoteEvents> {
        nonempty("event topic", topic)?;
        Ok(RemoteEvents {
            topic: topic.to_owned(),
        })
    }
}

#[derive(Clone)]
pub struct RemoteDict {
    transport: Transport,
    name: String,
    secret: Option<String>,
}

impl RemoteDict {
    async fn request(
        &self,
        operation: &str,
        path: &[(&str, String)],
        query: &[(&str, Value)],
        body: Option<Value>,
    ) -> Result<Value> {
        self.transport
            .call(
                "dicts",
                DICT_OPERATIONS,
                operation,
                &self.name,
                path,
                query,
                body,
                self.secret.as_deref(),
            )
            .await
    }

    pub async fn set(&self, key: &str, value: Value, ttl_seconds: Option<f64>) -> Result<()> {
        self.request(
            "set",
            &[("key", key.to_owned())],
            &[],
            Some(json!({"value": value, "ttl_seconds": ttl_seconds})),
        )
        .await?;
        Ok(())
    }

    pub async fn get(&self, key: &str) -> Result<Value> {
        self.request("get", &[("key", key.to_owned())], &[], None)
            .await
    }

    pub async fn delete(&self, key: &str) -> Result<()> {
        self.request("delete", &[("key", key.to_owned())], &[], None)
            .await?;
        Ok(())
    }

    pub async fn fetch(&self, key: &str, default: Value) -> Result<Value> {
        self.request(
            "fetch",
            &[("key", key.to_owned())],
            &[("default", default)],
            None,
        )
        .await
    }

    pub async fn pop(&self, key: &str, default: Value) -> Result<Value> {
        self.request(
            "pop",
            &[("key", key.to_owned())],
            &[],
            Some(json!({"default": default})),
        )
        .await
    }

    pub async fn count(&self) -> Result<u64> {
        let value = self.request("count", &[], &[], None).await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn contains(&self, key: &str) -> Result<bool> {
        let value = self
            .request("contains", &[("key", key.to_owned())], &[], None)
            .await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn clear(&self) -> Result<()> {
        self.request("clear", &[], &[], Some(json!({}))).await?;
        Ok(())
    }

    /// The C14 local-introspection predicate; it has no wire route.
    pub fn is_system(&self) -> bool {
        is_system_name(&self.name)
    }

    // --- local-only methods ---

    pub async fn keys(&self) -> Result<Vec<String>> {
        Err(dict_only("keys", "no streaming on the wire yet"))
    }

    pub async fn values(&self) -> Result<Vec<Value>> {
        Err(dict_only("values", "no streaming on the wire"))
    }

    pub async fn items(&self) -> Result<ItemPage> {
        Err(dict_only("items", "no streaming on the wire"))
    }

    pub async fn dump<W: Write + Send + 'static>(&self, _format: Format, _output: W) -> Result<W> {
        Err(dict_only("dump", "no chunked transfer yet"))
    }

    pub async fn load<R: BufRead + Send + 'static>(
        &self,
        _format: Format,
        _strategy: LoadStrategy,
        _input: R,
    ) -> Result<()> {
        Err(dict_only("load", "no chunked transfer yet"))
    }
}

#[derive(Clone)]
pub struct RemoteList {
    transport: Transport,
    name: String,
}

impl RemoteList {
    async fn request(
        &self,
        operation: &str,
        path: &[(&str, String)],
        query: &[(&str, Value)],
        body: Option<Value>,
    ) -> Result<Value> {
        self.transport
            .call(
                "lists",
                LIST_OPERATIONS,
                operation,
                &self.name,
                path,
                query,
                body,
                None,
            )
            .await
    }

    pub async fn clear(&self) -> Result<()> {
        self.request("clear", &[], &[], Some(json!({}))).await?;
        Ok(())
    }

    pub async fn contains(&self, value: Value) -> Result<bool> {
        let value = self
            .request("contains", &[], &[("value", value)], None)
            .await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn count(&self) -> Result<u64> {
        let value = self.request("count", &[], &[], None).await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn delete(&self, index: i64) -> Result<()> {
        self.request("delete", &[("index", index.to_string())], &[], None)
            .await?;
        Ok(())
    }

    pub async fn deque(&self) -> Result<Option<Value>> {
        let value = self.request("deque", &[], &[], Some(json!({}))).await?;
        Ok((!value.is_null()).then_some(value))
    }

    pub async fn get(&self, index: i64) -> Result<Value> {
        self.request("get", &[("index", index.to_string())], &[], None)
            .await
    }

    pub async fn insert(&self, index: i64, value: Value) -> Result<()> {
        self.request(
            "insert",
            &[("index", index.to_string())],
            &[],
            Some(json!({"value": value})),
        )
        .await?;
        Ok(())
    }

    pub async fn pop(&self) -> Result<Option<Value>> {
        let value = self.request("pop", &[], &[], Some(json!({}))).await?;
        Ok((!value.is_null()).then_some(value))
    }

    pub async fn prepend(&self, value: Value) -> Result<()> {
        self.request("prepend", &[], &[], Some(json!({"value": value})))
            .await?;
        Ok(())
    }

    pub async fn push(&self, value: Value) -> Result<()> {
        self.request("push", &[], &[], Some(json!({"value": value})))
            .await?;
        Ok(())
    }

    pub async fn set(&self, index: i64, value: Value) -> Result<()> {
        self.request(
            "set",
            &[("index", index.to_string())],
            &[],
            Some(json!({"value": value})),
        )
        .await?;
        Ok(())
    }

    // --- local-only methods ---

    pub async fn dump<W: Write + Send + 'static>(&self, _format: Format, _output: W) -> Result<W> {
        Err(list_only("dump", "no chunked transfer yet"))
    }

    pub async fn load<R: BufRead + Send + 'static>(
        &self,
        _format: Format,
        _strategy: LoadStrategy,
        _input: R,
    ) -> Result<()> {
        Err(list_only("load", "no chunked transfer yet"))
    }
}

#[derive(Clone)]
pub struct RemoteQueue {
    transport: Transport,
    name: String,
}

impl RemoteQueue {
    async fn request(
        &self,
        operation: &str,
        query: &[(&str, Value)],
        body: Option<Value>,
    ) -> Result<Value> {
        self.transport
            .call(
                "queues",
                QUEUE_OPERATIONS,
                operation,
                &self.name,
                &[],
                query,
                body,
                None,
            )
            .await
    }

    pub async fn put(&self, data: Value, priority: f64) -> Result<()> {
        self.request(
            "put",
            &[],
            Some(json!({"data": data, "priority": priority})),
        )
        .await?;
        Ok(())
    }

    pub async fn peek(&self) -> Result<Option<QueueItem>> {
        let value = self.request("peek", &[], None).await?;
        if value.is_null() {
            return Ok(None);
        }
        serde_json::from_value(value).map(Some).map_err(Error::from)
    }

    pub async fn get(&self, block: bool, timeout: Option<Duration>) -> Result<QueueItem> {
        let timeout = timeout.map(|timeout| timeout.as_secs_f64());
        let value = self
            .request(
                "get",
                &[],
                Some(json!({"block": block, "timeout": timeout})),
            )
            .await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn count(&self) -> Result<u64> {
        let value = self.request("count", &[], None).await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn clear(&self) -> Result<()> {
        self.request("clear", &[], Some(json!({}))).await?;
        Ok(())
    }

    // --- local-only methods ---

    pub async fn dump<W: Write + Send + 'static>(&self, _format: Format, _output: W) -> Result<W> {
        Err(queue_only("dump", "no chunked transfer yet"))
    }

    pub async fn load<R: BufRead + Send + 'static>(
        &self,
        _format: Format,
        _strategy: LoadStrategy,
        _input: R,
    ) -> Result<()> {
        Err(queue_only("load", "no chunked transfer yet"))
    }
}

#[derive(Clone)]
pub struct RemoteLog {
    transport: Transport,
    name: String,
}

impl RemoteLog {
    async fn request(
        &self,
        operation: &str,
        query: &[(&str, Value)],
        body: Option<Value>,
    ) -> Result<Value> {
        self.transport
            .call(
                "logs",
                LOG_OPERATIONS,
                operation,
                &self.name,
                &[],
                query,
                body,
                None,
            )
            .await
    }

    pub async fn log(&self, data: Value, timestamp: Option<f64>) -> Result<()> {
        self.request(
            "log",
            &[],
            Some(json!({"data": data, "timestamp": timestamp})),
        )
        .await?;
        Ok(())
    }

    /// The released range surface: inclusive bounds and an optional limit.
    /// Offset, explicit order and filter clauses stay on the local engine.
    pub async fn range(
        &self,
        start: Option<f64>,
        end: Option<f64>,
        limit: Option<u64>,
    ) -> Result<Vec<LogItem>> {
        let value = self
            .request(
                "range",
                &[
                    ("start", json!(start)),
                    ("end", json!(end)),
                    ("limit", json!(limit)),
                ],
                None,
            )
            .await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn count(&self) -> Result<u64> {
        let value = self.request("count", &[], None).await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn indexes(&self) -> Result<Vec<FieldIndex>> {
        let value = self.request("indexes", &[], None).await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn clear(&self) -> Result<()> {
        self.request("clear", &[], Some(json!({}))).await?;
        Ok(())
    }

    // --- local-only methods ---

    pub async fn live(&self, _poll_interval: Duration) -> Result<LogCursor> {
        Err(log_only("live", "infinite stream, no SSE yet"))
    }

    pub async fn explain(&self, _filters: &[Filter]) -> Result<QueryPlan> {
        Err(log_only(
            "explain",
            "Filter objects have no CLI or wire encoding yet — see issue #44",
        ))
    }

    pub async fn reindex(&self, _fields: Option<Vec<String>>) -> Result<u64> {
        Err(log_only(
            "reindex",
            "the local index is not exposed remotely",
        ))
    }

    pub async fn dump<W: Write + Send + 'static>(&self, _format: Format, _output: W) -> Result<W> {
        Err(log_only("dump", "no chunked transfer yet"))
    }

    pub async fn load<R: BufRead + Send + 'static>(
        &self,
        _format: Format,
        _strategy: LoadStrategy,
        _input: R,
    ) -> Result<()> {
        Err(log_only("load", "no chunked transfer yet"))
    }
}

#[derive(Clone)]
pub struct RemoteSketch {
    transport: Transport,
    name: String,
    capacity: u64,
    error_rate: f64,
}

impl RemoteSketch {
    async fn request(
        &self,
        operation: &str,
        query: &[(&str, Value)],
        body: Option<Value>,
    ) -> Result<Value> {
        let mut all = vec![
            ("capacity", json!(self.capacity)),
            ("error_rate", json!(self.error_rate)),
        ];
        all.extend_from_slice(query);
        self.transport
            .call(
                "sketches",
                SKETCH_OPERATIONS,
                operation,
                &self.name,
                &[],
                &all,
                body,
                None,
            )
            .await
    }

    pub async fn add(&self, item: &str) -> Result<()> {
        self.request("add", &[], Some(json!({"item": item})))
            .await?;
        Ok(())
    }

    /// The exact wire value, for a caller that needs to send a non-string and
    /// receive the server's native `TypeError`.
    pub async fn add_value(&self, item: Value) -> Result<()> {
        self.request("add", &[], Some(json!({"item": item})))
            .await?;
        Ok(())
    }

    pub async fn contains(&self, item: &str) -> Result<bool> {
        let value = self
            .request("contains", &[("item", json!(item))], None)
            .await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn contains_value(&self, item: Value) -> Result<bool> {
        let value = self.request("contains", &[("item", item)], None).await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn count(&self) -> Result<u64> {
        let value = self.request("count", &[], None).await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn clear(&self) -> Result<()> {
        self.request("clear", &[], Some(json!({}))).await?;
        Ok(())
    }
}

#[derive(Clone)]
pub struct RemoteBlob {
    transport: Transport,
    name: String,
}

impl RemoteBlob {
    async fn request(
        &self,
        operation: &str,
        path: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<Value> {
        self.transport
            .call(
                "blobs",
                BLOB_OPERATIONS,
                operation,
                &self.name,
                path,
                &[],
                body,
                None,
            )
            .await
    }

    pub async fn put(&self, key: &str, data: &[u8], metadata: Option<Value>) -> Result<()> {
        let data = base64::engine::general_purpose::STANDARD.encode(data);
        self.request(
            "put",
            &[("key", key.to_owned())],
            Some(json!({"data": data, "metadata": metadata})),
        )
        .await?;
        Ok(())
    }

    pub async fn set(&self, key: &str, data: &[u8]) -> Result<()> {
        let data = base64::engine::general_purpose::STANDARD.encode(data);
        self.request(
            "set",
            &[("key", key.to_owned())],
            Some(json!({"data": data})),
        )
        .await?;
        Ok(())
    }

    pub async fn get(&self, key: &str) -> Result<Vec<u8>> {
        let value = self
            .request("get", &[("key", key.to_owned())], None)
            .await?;
        let data: WireData = serde_json::from_value(value)?;
        decode_bytes(&data.data)
    }

    pub async fn fetch(&self, key: &str) -> Result<BlobItem> {
        let value = self
            .request("fetch", &[("key", key.to_owned())], None)
            .await?;
        let item: WireBlob = serde_json::from_value(value)?;
        Ok(BlobItem {
            key: item.key,
            data: decode_bytes(&item.data)?,
            metadata: item
                .metadata
                .map(|value| serde_json::to_string(&value))
                .transpose()?,
        })
    }

    pub async fn delete(&self, key: &str) -> Result<()> {
        self.request("delete", &[("key", key.to_owned())], None)
            .await?;
        Ok(())
    }

    pub async fn count(&self) -> Result<u64> {
        let value = self.request("count", &[], None).await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn contains(&self, key: &str) -> Result<bool> {
        let value = self
            .request("contains", &[("key", key.to_owned())], None)
            .await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn clear(&self) -> Result<()> {
        self.request("clear", &[], Some(json!({}))).await?;
        Ok(())
    }

    pub async fn keys(&self) -> Result<Vec<String>> {
        let value = self.request("keys", &[], None).await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn items(&self) -> Result<Vec<(String, Vec<u8>)>> {
        let value = self.request("items", &[], None).await?;
        let rows: Vec<WireBlob> = serde_json::from_value(value)?;
        rows.into_iter()
            .map(|row| Ok((row.key, decode_bytes(&row.data)?)))
            .collect()
    }

    // --- local-only methods ---

    pub async fn dump<W: Write + Send + 'static>(&self, _format: Format, _output: W) -> Result<W> {
        Err(blob_only("dump", "no chunked transfer yet"))
    }

    pub async fn load<R: BufRead + Send + 'static>(
        &self,
        _format: Format,
        _strategy: LoadStrategy,
        _input: R,
    ) -> Result<()> {
        Err(blob_only("load", "no chunked transfer yet"))
    }
}

#[derive(Clone)]
pub struct RemoteDocs {
    transport: Transport,
    name: String,
}

impl RemoteDocs {
    async fn request(&self, operation: &str, body: Option<Value>) -> Result<Value> {
        self.transport
            .call(
                "docs",
                DOCS_OPERATIONS,
                operation,
                &self.name,
                &[],
                &[],
                body,
                None,
            )
            .await
    }

    /// Store one document from its raw JSON text. The id may be omitted, in
    /// which case the native manager generates one.
    pub async fn index_raw(
        &self,
        id: Option<&str>,
        body: String,
        fts: bool,
        fuzzy: bool,
    ) -> Result<Doc> {
        let body: Value = serde_json::from_str(&body)?;
        let value = self
            .request(
                "index",
                Some(json!({
                    "id": id,
                    "body": body,
                    "fts": fts,
                    "fuzzy": fuzzy,
                })),
            )
            .await?;
        parse_doc(value)
    }

    pub async fn get(&self, id: &str) -> Result<Doc> {
        let value = self
            .transport
            .call(
                "docs",
                DOCS_OPERATIONS,
                "get",
                &self.name,
                &[("id", id.to_owned())],
                &[],
                None,
                None,
            )
            .await?;
        parse_doc(value)
    }

    pub async fn get_many(&self, ids: Vec<String>) -> Result<Vec<Doc>> {
        let value = self.request("get_many", Some(json!({"ids": ids}))).await?;
        let rows: Vec<WireDoc> = serde_json::from_value(value)?;
        rows.into_iter()
            .map(|row| {
                Ok(Doc {
                    id: row.id,
                    body: serde_json::to_string(&row.body)?,
                })
            })
            .collect()
    }

    pub async fn drop(&self, id: &str) -> Result<()> {
        self.transport
            .call(
                "docs",
                DOCS_OPERATIONS,
                "drop",
                &self.name,
                &[("id", id.to_owned())],
                &[],
                None,
                None,
            )
            .await?;
        Ok(())
    }

    pub fn query(&self) -> RemoteDocQuery {
        RemoteDocQuery {
            documents: self.clone(),
            query: crate::DocQuery::default(),
        }
    }

    pub async fn search(&self, query: crate::DocQuery) -> Result<Vec<ScoredDoc>> {
        let sort = if query.sort.is_empty() {
            Value::Null
        } else {
            json!(
                query
                    .sort
                    .iter()
                    .map(|(field, order)| json!([field, order_str(*order)]))
                    .collect::<Vec<_>>()
            )
        };
        let filters = if query.filters.is_empty() {
            Value::Null
        } else {
            filters_wire(&query.filters)
        };
        let value = self
            .request(
                "search",
                Some(json!({
                    "query": &query.fts,
                    "on": &query.on,
                    "fuzzy": query.fuzzy.is_some(),
                    "fuzzy_query": &query.fuzzy,
                    "filters": filters,
                    "sort": sort,
                    "limit": query.limit,
                    "offset": query.offset,
                })),
            )
            .await?;
        let rows: Vec<WireScoredDoc> = serde_json::from_value(value)?;
        rows.into_iter()
            .map(|row| {
                Ok(ScoredDoc {
                    id: row.document.id,
                    body: serde_json::to_string(&row.document.body)?,
                    score: row.score,
                })
            })
            .collect()
    }

    pub async fn count(&self) -> Result<u64> {
        let value = self.request("count", None).await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn clear(&self) -> Result<()> {
        self.request("clear", Some(json!({}))).await?;
        Ok(())
    }

    // --- local-only methods ---

    pub async fn dump<W: Write + Send + 'static>(&self, _format: Format, _output: W) -> Result<W> {
        Err(docs_only("dump", "no chunked transfer yet"))
    }

    pub async fn load<R: BufRead + Send + 'static>(
        &self,
        _format: Format,
        _strategy: LoadStrategy,
        _input: R,
    ) -> Result<()> {
        Err(docs_only("load", "no chunked transfer yet"))
    }
}

/// A fluent document query over the one `search` route. It accumulates the
/// same clauses as the local [`crate::DocQuery`], so a remote query is not a
/// reduced dialect.
#[derive(Clone)]
pub struct RemoteDocQuery {
    documents: RemoteDocs,
    query: crate::DocQuery,
}

impl RemoteDocQuery {
    pub fn fts(mut self, query: impl Into<String>, on: Vec<String>) -> Self {
        self.query.fts = Some(query.into());
        self.query.on = on;
        self
    }

    pub fn fuzzy(mut self, query: impl Into<String>) -> Self {
        self.query.fuzzy = Some(query.into());
        self
    }

    pub fn filter(mut self, filter: Filter) -> Self {
        self.query.filters.push(filter);
        self
    }

    pub fn filters(mut self, filters: impl IntoIterator<Item = Filter>) -> Self {
        self.query.filters.extend(filters);
        self
    }

    pub fn sort(mut self, field: impl Into<String>, order: crate::Order) -> Self {
        self.query.sort.push((field.into(), order));
        self
    }

    pub fn limit(mut self, limit: i64) -> Self {
        self.query.limit = Some(limit);
        self
    }

    pub fn offset(mut self, offset: i64) -> Self {
        self.query.offset = Some(offset);
        self
    }

    pub async fn execute(self) -> Result<Vec<ScoredDoc>> {
        self.documents.search(self.query).await
    }
}

#[derive(Clone)]
pub struct RemoteVectors {
    transport: Transport,
    name: String,
    dim: Option<usize>,
    metric: Option<String>,
    exact_bytes: Option<usize>,
}

impl RemoteVectors {
    fn factory(&self) -> Vec<(&'static str, Value)> {
        let mut values = Vec::new();
        if let Some(dim) = self.dim {
            values.push(("dim", json!(dim)));
        }
        if let Some(metric) = &self.metric {
            values.push(("metric", json!(metric)));
        }
        if let Some(exact_bytes) = self.exact_bytes {
            values.push(("exact_bytes", json!(exact_bytes)));
        }
        values
    }

    async fn request(
        &self,
        operation: &str,
        path: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<Value> {
        let factory = self.factory();
        self.transport
            .call(
                "vectors",
                VECTOR_OPERATIONS,
                operation,
                &self.name,
                path,
                &factory,
                body,
                None,
            )
            .await
    }

    pub async fn set(&self, id: &str, vector: Vec<f32>) -> Result<()> {
        self.set_with(id, vector, None).await
    }

    /// Store a vector with metadata given as raw JSON text, matching the local
    /// `Vectors::set_with`.
    pub async fn set_with(&self, id: &str, vector: Vec<f32>, metadata: Option<&str>) -> Result<()> {
        let metadata = metadata.map(serde_json::from_str::<Value>).transpose()?;
        self.request(
            "set",
            &[("id", id.to_owned())],
            Some(json!({"vector": vector, "metadata": metadata})),
        )
        .await?;
        Ok(())
    }

    pub async fn get(&self, id: &str) -> Result<Vec<f32>> {
        self.fetch(id).await.map(|item| item.vector)
    }

    pub async fn fetch(&self, id: &str) -> Result<VectorItem> {
        let value = self.request("get", &[("id", id.to_owned())], None).await?;
        let item: WireVector = serde_json::from_value(value)?;
        Ok(VectorItem {
            id: item.id,
            vector: item.vector,
            metadata: metadata_string(item.metadata)?,
            score: item.score,
        })
    }

    pub async fn delete(&self, id: &str) -> Result<()> {
        self.request("delete", &[("id", id.to_owned())], None)
            .await?;
        Ok(())
    }

    pub async fn count(&self) -> Result<u64> {
        let value = self.request("count", &[], None).await?;
        serde_json::from_value(value).map_err(Error::from)
    }

    pub async fn clear(&self) -> Result<()> {
        self.request("clear", &[], Some(json!({}))).await?;
        Ok(())
    }

    pub async fn near(&self, query: Vec<f32>, options: Near) -> Result<Search> {
        let filters = if options.filters.is_empty() {
            Value::Null
        } else {
            filters_wire(&options.filters)
        };
        let value = self
            .request(
                "near",
                &[],
                Some(json!({
                    "query": query,
                    "k": options.k,
                    "candidate_ids": options.candidate_ids,
                    "filters": filters,
                    "recall": options.recall,
                    "exact": options.exact,
                })),
            )
            .await?;
        let payload: WireSearch = serde_json::from_value(value)?;
        let hits = payload
            .hits
            .into_iter()
            .map(|hit| {
                Ok(Hit {
                    id: hit.id,
                    distance: hit.distance,
                    vector: hit.vector,
                    metadata: metadata_string(hit.metadata)?,
                    score: hit.score,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let recall_estimate = payload.stats.recall.filter(|recall| *recall >= 0.0);
        Ok(Search {
            hits,
            stats: SearchStats {
                exact: payload.stats.exact,
                ef: payload.stats.ef,
                visited: payload.stats.visited,
                recall_estimate,
                saturated: payload.stats.saturated,
                filter_walk: payload.stats.filter_walk,
                millis: payload.stats.millis,
            },
        })
    }
}

#[derive(Clone)]
pub struct RemoteGraph {
    name: String,
}

impl RemoteGraph {
    pub fn name(&self) -> &str {
        &self.name
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn link(
        &self,
        _source: String,
        _target: String,
        _label: String,
        _metadata: Option<String>,
    ) -> Result<()> {
        Err(c2("graph", "link"))
    }

    pub async fn unlink(&self, _source: &str, _target: &str, _label: &str) -> Result<()> {
        Err(c2("graph", "unlink"))
    }

    pub async fn linked(&self, _source: &str, _target: &str, _label: &str) -> Result<bool> {
        Err(c2("graph", "linked"))
    }

    pub async fn get(&self, _source: &str, _target: &str, _label: &str) -> Result<Edge> {
        Err(c2("graph", "get"))
    }

    pub async fn children(&self, _source: &str, _label: Option<&str>) -> Result<Vec<String>> {
        Err(c2("graph", "children"))
    }

    pub async fn parents(&self, _target: &str, _label: Option<&str>) -> Result<Vec<String>> {
        Err(c2("graph", "parents"))
    }

    pub async fn edges(&self, _source: &str, _label: Option<&str>) -> Result<Vec<Edge>> {
        Err(c2("graph", "edges"))
    }

    pub async fn count(&self) -> Result<u64> {
        Err(c2("graph", "count"))
    }

    pub async fn clear(&self) -> Result<()> {
        Err(c2("graph", "clear"))
    }
}

#[derive(Clone)]
pub struct RemoteChannel {
    name: String,
}

impl RemoteChannel {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub async fn publish(&self, _payload: &Value) -> Result<f64> {
        Err(c2("channel", "publish"))
    }

    pub async fn history(&self, _limit: i64) -> Result<Vec<ChannelMessage>> {
        Err(c2("channel", "history"))
    }

    pub async fn count(&self) -> Result<i64> {
        Err(c2("channel", "count"))
    }

    pub async fn clear(&self) -> Result<()> {
        Err(c2("channel", "clear"))
    }

    pub async fn listen(&self) -> Result<Subscription> {
        Err(c2("channel", "listen"))
    }
}

#[derive(Clone)]
pub struct RemoteLock {
    name: String,
    options: crate::LockOptions,
}

impl RemoteLock {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn options(&self) -> &crate::LockOptions {
        &self.options
    }

    pub async fn acquire(&self, _block: bool) -> Result<bool> {
        Err(c2("lock", "acquire"))
    }

    pub async fn acquire_with(&self, _options: crate::LockOptions, _block: bool) -> Result<bool> {
        Err(c2("lock", "acquire"))
    }

    pub async fn renew(&self, _lock_ttl: Option<Duration>) -> Result<bool> {
        Err(c2("lock", "renew"))
    }

    pub async fn release(&self) -> Result<()> {
        Err(c2("lock", "release"))
    }

    pub async fn clear(&self) -> Result<bool> {
        Err(c2("lock", "clear"))
    }
}

#[derive(Clone)]
pub struct RemoteEvents {
    topic: String,
}

impl RemoteEvents {
    pub fn topic(&self) -> &str {
        &self.topic
    }

    pub async fn attach<F>(&self, _event: &str, _callback: F) -> Result<EventHandler>
    where
        F: Fn(crate::EventRecord) + Send + Sync + 'static,
    {
        Err(c2("events", "attach"))
    }

    pub async fn detach(&self, _handler: &EventHandler) -> Result<()> {
        Err(c2("events", "detach"))
    }

    pub async fn emit<T>(&self, _event: &str, _payload: &T) -> Result<crate::EventRecord>
    where
        T: serde::Serialize,
    {
        Err(c2("events", "emit"))
    }
}

fn order_str(order: crate::Order) -> &'static str {
    match order {
        crate::Order::Asc => "ASC",
        crate::Order::Desc => "DESC",
    }
}

fn filters_wire(filters: &[Filter]) -> Value {
    Value::Array(
        filters
            .iter()
            .map(|filter| {
                json!({
                    "path": filter.path,
                    "operator": filter.operator.as_str(),
                    "value": filter.value,
                })
            })
            .collect(),
    )
}

fn metadata_string(value: Option<Value>) -> Result<Option<String>> {
    value
        .map(|value| serde_json::to_string(&value).map_err(Error::from))
        .transpose()
}

fn decode_bytes(value: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(value)
        .map_err(|_| Error::Invalid("data is not valid base64".into()))
}

fn parse_doc(value: Value) -> Result<Doc> {
    let doc: WireDoc = serde_json::from_value(value)?;
    Ok(Doc {
        id: doc.id,
        body: serde_json::to_string(&doc.body)?,
    })
}

#[derive(Deserialize)]
struct WireDoc {
    id: String,
    body: Value,
}

#[derive(Deserialize)]
struct WireScoredDoc {
    document: WireDoc,
    score: Option<f64>,
}

#[derive(Deserialize)]
struct WireData {
    data: String,
}

#[derive(Deserialize)]
struct WireBlob {
    key: String,
    data: String,
    #[serde(default)]
    metadata: Option<Value>,
}

#[derive(Deserialize)]
struct WireVector {
    id: String,
    vector: Vec<f32>,
    #[serde(default)]
    metadata: Option<Value>,
    #[serde(default)]
    score: f32,
}

#[derive(Deserialize)]
struct WireHit {
    id: String,
    distance: f32,
    vector: Vec<f32>,
    #[serde(default)]
    metadata: Option<Value>,
    #[serde(default)]
    score: f32,
}

fn wire_count<'de, D>(deserializer: D) -> std::result::Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let number = serde_json::Number::deserialize(deserializer)?;
    if let Some(value) = number.as_u64() {
        return u32::try_from(value).map_err(|_| {
            <D::Error as serde::de::Error>::custom(format!("count {value} exceeds u32::MAX"))
        });
    }
    let value = number
        .as_f64()
        .ok_or_else(|| <D::Error as serde::de::Error>::custom("count is not a number"))?;
    if !value.is_finite() || value < 0.0 || value > f64::from(u32::MAX) || value.fract() != 0.0 {
        return Err(<D::Error as serde::de::Error>::custom(format!(
            "count {value} is not a finite non-negative integer within u32"
        )));
    }
    Ok(value as u32)
}

#[derive(Deserialize)]
struct WireStats {
    exact: bool,
    // The Python native manager reports every stat as a float, even the
    // integer-valued counters, so accept both wire encodings and narrow only
    // integral values that fit the public u32 fields.
    #[serde(deserialize_with = "wire_count")]
    ef: u32,
    #[serde(deserialize_with = "wire_count")]
    visited: u32,
    #[serde(default)]
    recall: Option<f32>,
    saturated: bool,
    filter_walk: bool,
    millis: f32,
}

#[derive(Deserialize)]
struct WireSearch {
    hits: Vec<WireHit>,
    stats: WireStats,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn operation_count(tables: &[&'static [Operation]]) -> usize {
        tables.iter().map(|table| table.len()).sum()
    }

    fn path_set(tables: &[(&str, &'static [Operation])]) -> BTreeSet<String> {
        tables
            .iter()
            .flat_map(|(family, table)| {
                table
                    .iter()
                    .map(move |operation| format!("/{family}/{{name}}{}", operation.path))
            })
            .collect()
    }

    #[test]
    fn the_public_tables_are_the_reviewed_fifty_six_over_forty_seven() {
        let tables = [
            DICT_OPERATIONS,
            LIST_OPERATIONS,
            QUEUE_OPERATIONS,
            LOG_OPERATIONS,
            SKETCH_OPERATIONS,
            BLOB_OPERATIONS,
            DOCS_OPERATIONS,
            VECTOR_OPERATIONS,
        ];
        assert_eq!(operation_count(&tables), 56);
        assert_eq!(
            BLOB_OPERATIONS.len() + DOCS_OPERATIONS.len() + VECTOR_OPERATIONS.len(),
            23
        );
        let paths = path_set(&[
            ("dicts", DICT_OPERATIONS),
            ("lists", LIST_OPERATIONS),
            ("queues", QUEUE_OPERATIONS),
            ("logs", LOG_OPERATIONS),
            ("sketches", SKETCH_OPERATIONS),
            ("blobs", BLOB_OPERATIONS),
            ("docs", DOCS_OPERATIONS),
            ("vectors", VECTOR_OPERATIONS),
        ]);
        assert_eq!(paths.len(), 47);
        assert!(C2_OPERATIONS.len() == 21);
    }

    #[test]
    fn every_c2_operation_has_a_proxy() {
        for (manager, operation) in C2_OPERATIONS {
            assert!(
                ["graph", "channel", "lock", "events"].contains(manager),
                "unexpected C2 manager {manager}"
            );
            assert!(!operation.is_empty());
        }
    }

    #[test]
    fn path_values_are_percent_encoded_once() {
        let client = Client::new("http://127.0.0.1:9").expect("client");
        let mut url = client.transport.base.clone();
        {
            let mut path = url.path_segments_mut().unwrap();
            path.push("dicts");
            path.push("a b/c");
            path.push("key?#");
        }
        assert_eq!(url.as_str(), "http://127.0.0.1:9/dicts/a%20b%2Fc/key%3F%23");
    }

    fn parse_wire_stats(
        ef: Value,
        visited: Value,
    ) -> std::result::Result<WireStats, serde_json::Error> {
        serde_json::from_value(json!({
            "exact": true,
            "ef": ef,
            "visited": visited,
            "recall": null,
            "saturated": false,
            "filter_walk": false,
            "millis": 0.5,
        }))
    }

    #[test]
    fn wire_stats_decode_integral_numbers_and_integers() {
        let stats = parse_wire_stats(json!(0.0), json!(3.0)).expect("integral numbers");
        assert_eq!((stats.ef, stats.visited), (0, 3));
        let stats = parse_wire_stats(json!(7), json!(9)).expect("integers");
        assert_eq!((stats.ef, stats.visited), (7, 9));
    }

    #[test]
    fn wire_stats_decode_the_u32_maximum_in_both_encodings() {
        let maximum = u64::from(u32::MAX);
        let stats = parse_wire_stats(json!(maximum), json!(maximum)).expect("integer maximum");
        assert_eq!((stats.ef, stats.visited), (u32::MAX, u32::MAX));
        let float_maximum = f64::from(u32::MAX);
        let stats =
            parse_wire_stats(json!(float_maximum), json!(float_maximum)).expect("float maximum");
        assert_eq!((stats.ef, stats.visited), (u32::MAX, u32::MAX));
    }

    #[test]
    fn wire_stats_reject_negative_fractional_and_out_of_range_counts() {
        for value in [json!(-1), json!(-1.0), json!(1.5), json!(0.25)] {
            assert!(
                parse_wire_stats(value.clone(), json!(3)).is_err(),
                "ef accepted {value}"
            );
            assert!(
                parse_wire_stats(json!(3), value.clone()).is_err(),
                "visited accepted {value}"
            );
        }
        for value in [
            json!(u64::from(u32::MAX) + 1),
            json!(4294967296.0),
            json!(1e20),
            json!("3"),
            json!(true),
        ] {
            assert!(
                parse_wire_stats(value.clone(), json!(3)).is_err(),
                "ef accepted {value}"
            );
            assert!(
                parse_wire_stats(json!(3), value.clone()).is_err(),
                "visited accepted {value}"
            );
        }
    }
}
