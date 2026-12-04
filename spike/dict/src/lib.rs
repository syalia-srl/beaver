//! Async dictionary, list, priority queue, time-log and blob storage sharing
//! Beaver 2.5's SQLite format.
#[cfg(not(target_arch = "wasm32"))]
mod backup;
mod blob;
mod blob_schema;
mod channel;
mod channel_schema;
#[cfg(all(feature = "remote", not(target_arch = "wasm32")))]
mod client;
mod dictionary;
mod docs;
mod docs_schema;
mod events;
mod field_index;
mod format;
mod fracdex;
mod graph;
mod graph_schema;
mod json;
mod legacy_hash;
mod list;
mod list_schema;
mod lock;
mod lock_schema;
mod log;
mod log_schema;
#[cfg(not(target_arch = "wasm32"))]
mod migrate;
mod operation;
mod queue;
mod queue_schema;
mod security;
mod sketch;
mod sketch_db;
mod sketch_format;
mod sketch_schema;
mod sql;
mod vector_graph;
mod vectors;
mod vectors_schema;

#[cfg(not(target_arch = "wasm32"))]
pub use backup::{CheckpointMode, CheckpointResult, restore_database, restore_database_with};
pub use blob::{Blob, BlobItem};
pub use channel::{Channel, ChannelMessage, Subscription};
#[cfg(all(feature = "remote", not(target_arch = "wasm32")))]
pub use client::{
    BLOB_OPERATIONS as REMOTE_BLOB_OPERATIONS, C2_OPERATIONS, Client, ClientBuilder,
    DICT_OPERATIONS as REMOTE_DICT_OPERATIONS, DOCS_OPERATIONS as REMOTE_DOCS_OPERATIONS,
    LIST_OPERATIONS as REMOTE_LIST_OPERATIONS, LOG_OPERATIONS as REMOTE_LOG_OPERATIONS,
    Operation as RemoteOperation, QUEUE_OPERATIONS as REMOTE_QUEUE_OPERATIONS, RemoteBlob,
    RemoteChannel, RemoteDict, RemoteDocQuery, RemoteDocs, RemoteEvents, RemoteGraph, RemoteList,
    RemoteLock, RemoteLog, RemoteQueue, RemoteSketch, RemoteVectors,
    SKETCH_OPERATIONS as REMOTE_SKETCH_OPERATIONS, VECTOR_OPERATIONS as REMOTE_VECTOR_OPERATIONS,
};
pub use dictionary::{Dictionary, ItemCursor, ItemPage, PageSize, SetEntry, is_system_name};
pub use docs::{Doc, DocQuery, Docs, ScoredDoc};
pub use events::{EventFailure, EventHandler, EventRecord, EventStream, Events};
pub use format::{Format, LoadStrategy, StagedOutput};
pub use graph::{Edge, Graph};
pub use json::{deserialize_json_value, parse_json, parse_json_slice, parse_list_json};
pub use list::{List, ListBatch, ListSlice};
pub use lock::{Lock, LockOptions};
pub use log::{
    CancelToken, FieldIndex, Filter, Log, LogCursor, LogItem, LogRange, Operator, Order, QueryPlan,
};
#[cfg(not(target_arch = "wasm32"))]
pub use migrate::{
    MigrateCancellation, MigrationReport, migrate_database, migrate_database_with, plan_migration,
    plan_migration_with, recover_real_lists, recover_real_lists_with,
};
pub use queue::{Queue, QueueItem};
pub use sketch::{Sketch, SketchOptions};
pub use sketch_db::{SketchStats, SketchStore};
pub use sql::{SqlArguments, SqlCursor, SqlParam, SqlRows};
pub use vectors::{
    Hit, Metric, Near, Search, SearchStats, Stats, VectorItem, VectorOptions, Vectors,
};

use async_lock::{Mutex as AsyncMutex, MutexGuardArc};
use futures_lite::future::race;
#[cfg(not(target_arch = "wasm32"))]
use rusqlite::OpenFlags;
use rusqlite::{Connection, ErrorCode};
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use web_time::Instant;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Sql(rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("get from an empty queue")]
    QueueEmpty,
    #[error("timeout expired while waiting for a queue item")]
    QueueTimeout,
    #[error("missing key: {0}")]
    Missing(String),
    #[error("list index out of range: {0}")]
    ListIndex(i64),
    #[error("{0}")]
    Invalid(String),
    #[error(
        "cannot index {kind} {name:?}, item {item_key:?}, field {field:?} of type {value_type}: {reason}"
    )]
    UnindexableField {
        kind: String,
        name: String,
        item_key: String,
        field: String,
        value_type: &'static str,
        reason: &'static str,
    },
    #[error("raw SQL is not allowed here: {0}")]
    SqlDenied(String),
    #[error("ttl_seconds must be finite and positive")]
    InvalidTtl,
    #[error("reserved dictionary namespace: {0}")]
    ReservedNamespace(String),
    #[error("unsupported database format: {0}")]
    UnsupportedSchema(String),
    #[error("legacy Beaver table: {0}")]
    LegacySchema(String),
    #[error("destination already exists: {0}")]
    DestinationExists(String),
    #[error("{0}")]
    PublishedNotDurable(String),
    #[error("database was opened read-only; writes are not allowed")]
    ReadOnly,
    #[error(
        "read-only open could not use SQLite's shared read snapshot: {0}; \
         use open_sealed_read_only only when the source is sealed, or copy a \
         consistent snapshot with SQLite's backup API or VACUUM INTO"
    )]
    ReadOnlyUnavailable(String),
    #[error(
        "read-only open refused: a hot -journal sidecar needs recovery ({0}); \
         recover it with a writable open, or copy a consistent snapshot"
    )]
    HotJournal(String),
    #[error("cannot establish a unique SQLite sidecar pathname: {0}")]
    AmbiguousSource(String),
    #[error("dictionary credentials are required")]
    CredentialsRequired,
    #[error("incorrect dictionary credentials")]
    IncorrectCredentials,
    #[error("invalid or changed dictionary security metadata")]
    SecurityMetadata,
    #[error("cannot enable encryption on a nonempty plaintext dictionary")]
    PlaintextDictionary,
    #[error("cannot authenticate stored ciphertext")]
    Ciphertext,
    #[error("secure randomness unavailable")]
    Randomness,
    #[error("database lock wait timed out")]
    LockTimeout,
    #[cfg(not(target_arch = "wasm32"))]
    #[error(
        "cannot promote the read snapshot to a writer; roll back and start a write transaction"
    )]
    SnapshotConflict,
    #[error("session closed")]
    SessionClosed,
    #[error("event bus is closed")]
    BusClosed,
    #[error("SQL RETURNING spool limit reached ({0})")]
    SqlSpoolLimit(&'static str),
    #[error("SQL cursor failed: {0}")]
    SqlCursorFailed(#[source] Arc<Error>),
    #[error(
        "manager operation did not start because an earlier SQL cursor could not be drained: {0}"
    )]
    SqlDrainFailed(#[source] Arc<Error>),
    #[error(
        "closing an OPFS SQL spool failed; close the database and restart the worker before reusing OPFS: {0}"
    )]
    SqlSpoolRecovery(i32),
    #[error("operation canceled")]
    Cancelled,
    #[error("SQLite connection could not be returned to autocommit")]
    UnusableConnection,
    #[error("database worker failed: {0}")]
    Worker(String),
    /// A method that only exists on a local handle. The message is the
    /// reviewed declaration, so a remote caller learns why instead of
    /// receiving a plausible empty result.
    #[error("{0}")]
    LocalOnly(String),
    /// The request never produced an HTTP response: DNS, connect, TLS, read or
    /// body failure. A dropped future cancels the request and leaves the
    /// shared connection pool usable.
    #[error("remote request failed: {0}")]
    Http(String),
    /// The server answered with the reviewed `{error, message, detail}`
    /// envelope. `error` is the server's class name, preserved verbatim.
    #[error("remote server returned {status} {error}: {message}")]
    Remote {
        status: u16,
        error: String,
        message: String,
        detail: Option<serde_json::Value>,
    },
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(&error, rusqlite::Error::SqliteFailure(code, _)
            if code.extended_code == rusqlite::ffi::SQLITE_BUSY_SNAPSHOT)
        {
            return Self::SnapshotConflict;
        }
        match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy) => Self::LockTimeout,
            #[cfg(target_arch = "wasm32")]
            Some(ErrorCode::DatabaseLocked) => Self::LockTimeout,
            Some(ErrorCode::NotADatabase) => Self::UnsupportedSchema("expected SQLite".into()),
            _ => Self::Sql(error),
        }
    }
}
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(not(target_arch = "wasm32"))]
async fn work<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|error| Error::Worker(error.to_string()))?
}

#[cfg(target_arch = "wasm32")]
async fn work<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    f()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadOnlyMode {
    /// SQLite's ordinary read-only connection: it takes shared read locks and
    /// reads the committed WAL state, so a live writer is safe and a writer
    /// that starts after open remains visible to later reads. SQLite may
    /// create or map the `-shm` coordination sidecar; it never writes the
    /// database or its `-wal`.
    Locked,
    /// The caller asserts the source is sealed: no writer now or ever. SQLite
    /// opens it through `immutable=1` and takes no locks. This is the explicit
    /// contract for read-only media; it is never inferred from permissions,
    /// sidecar sizes, or a failed locked open.
    Sealed,
}

#[derive(Clone)]
pub struct Database {
    connection: Arc<AsyncMutex<Connection>>,
    vector_cache_id: u64,
    timeout: Option<Duration>,
    read_only: bool,
    #[cfg(all(feature = "python", not(target_arch = "wasm32")))]
    subscription_file: Option<(std::path::PathBuf, Option<ReadOnlyMode>)>,
    #[cfg(all(feature = "python", not(target_arch = "wasm32")))]
    memory_subscription_boundary: Option<Arc<std::sync::atomic::AtomicI64>>,
    /// The private consistent snapshot a legacy 2.5 file was upgraded into.
    /// Dropping it removes the copy; the source is never touched.
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(dead_code)] // Owns the private directory; dropping the handle removes it.
    snapshot: Option<Arc<tempfile::TempDir>>,
    sketches: Arc<sketch_db::ArenaMap>,
    channels: Arc<channel::Hub>,
    events: Arc<events::BusCache>,
    write_cursors: Arc<sql::WriteCursors>,
}

impl Database {
    pub async fn open(path: String) -> Result<Self> {
        #[cfg(not(target_arch = "wasm32"))]
        return Self::open_inner(path, None, false, None).await;
        #[cfg(target_arch = "wasm32")]
        Self::open_with_timeout(path, Duration::from_secs(5)).await
    }

    pub async fn open_with_timeout(path: String, timeout: Duration) -> Result<Self> {
        Self::open_inner(path, Some(timeout), false, None).await
    }

    /// Open an existing file for reading only through SQLite's ordinary
    /// read-only connection. SQLite takes shared read locks, reads the
    /// committed WAL, and keeps a stable snapshot for the duration of a read
    /// transaction. A writer that was already open, or one that starts after
    /// this open, is safe: later reads see its committed rows, and a read
    /// transaction does not. SQLite may create or map the `-shm` coordination
    /// sidecar; the database and its `-wal` are never written.
    ///
    /// Beaver creates no table, stamps no version, and changes no journal
    /// pragma. A missing, partial, foreign, historical or 1.x schema is refused
    /// without a write. A complete 2.5 archive is read from a private,
    /// consistent `VACUUM INTO` snapshot upgraded in a temporary directory, so
    /// the original is never modified.
    ///
    /// When SQLite cannot take the read snapshot (a hot journal needs recovery,
    /// the source or its directory denies the required lock, or a sidecar has
    /// an unusable type), the open fails with `ReadOnlyUnavailable` or
    /// `HotJournal`. It never falls back to `immutable=1`.
    pub async fn open_read_only(path: String) -> Result<Self> {
        Self::open_inner(path, None, false, Some(ReadOnlyMode::Locked)).await
    }

    pub async fn open_read_only_with_timeout(path: String, timeout: Duration) -> Result<Self> {
        Self::open_inner(path, Some(timeout), false, Some(ReadOnlyMode::Locked)).await
    }

    /// Open a source that the caller asserts is sealed: no writer exists now,
    /// and none will start while this handle lives. The file is opened as
    /// `file:<absolute path>?immutable=1`, so SQLite takes no lock and creates
    /// no `-shm`. This promise is the caller's; beaver cannot verify it from
    /// file modes or sidecar sizes, and never selects this mode on its own.
    /// Use it for read-only media, not for a file a writer may still touch.
    pub async fn open_sealed_read_only(path: String) -> Result<Self> {
        Self::open_inner(path, None, false, Some(ReadOnlyMode::Sealed)).await
    }

    pub async fn open_sealed_read_only_with_timeout(
        path: String,
        timeout: Duration,
    ) -> Result<Self> {
        Self::open_inner(path, Some(timeout), false, Some(ReadOnlyMode::Sealed)).await
    }

    /// `synchronous` selects FULL commits on a disk file. The default is NORMAL,
    /// the durability level WAL already gives a committed transaction. A
    /// connection without WAL, or without a file behind it, keeps its current
    /// level and applies only the FULL opt-in.
    pub async fn open_with_synchronous(
        path: String,
        timeout: Option<Duration>,
        synchronous: bool,
    ) -> Result<Self> {
        Self::open_inner(path, timeout, synchronous, None).await
    }

    async fn open_inner(
        path: String,
        timeout: Option<Duration>,
        synchronous: bool,
        read_only: Option<ReadOnlyMode>,
    ) -> Result<Self> {
        #[cfg(all(feature = "python", not(target_arch = "wasm32")))]
        let memory_subscription_boundary = (path == ":memory:").then(Arc::default);
        #[cfg(not(target_arch = "wasm32"))]
        let (connection, snapshot) = open_native(path, timeout, synchronous, read_only).await?;
        #[cfg(target_arch = "wasm32")]
        let connection = {
            if read_only.is_some() {
                return Err(Error::Invalid(
                    "read_only is not available in the browser".into(),
                ));
            }
            work(move || {
                let connection = Connection::open(path)?;
                connection
                    .busy_timeout(timeout.unwrap().min(Duration::from_millis(i32::MAX as u64)))?;
                initialize(&connection, true)?;
                set_synchronous(&connection, synchronous, false)?;
                connection.busy_timeout(Duration::ZERO)?;
                Ok(connection)
            })
            .await?
        };
        #[cfg(all(feature = "python", not(target_arch = "wasm32")))]
        let subscription_file = connection
            .path()
            .filter(|path| !path.is_empty())
            .map(|path| (std::path::PathBuf::from(path), read_only));
        Ok(Self {
            #[cfg(all(feature = "python", not(target_arch = "wasm32")))]
            subscription_file,
            #[cfg(all(feature = "python", not(target_arch = "wasm32")))]
            memory_subscription_boundary,
            connection: Arc::new(AsyncMutex::new(connection)),
            vector_cache_id: vectors::next_cache_id(),
            timeout,
            read_only: read_only.is_some(),
            #[cfg(not(target_arch = "wasm32"))]
            snapshot,
            sketches: Arc::new(sketch_db::arena_map()),
            channels: Arc::new(channel::Hub::new()),
            events: Arc::new(Mutex::new(std::collections::HashMap::new())),
            write_cursors: Arc::default(),
        })
    }

    /// Whether this handle was opened read-only. Both read-only constructors
    /// set it.
    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// The SQLite `synchronous` level in force: 1 for NORMAL, 2 for FULL.
    pub async fn synchronous(&self) -> Result<i64> {
        let connection = self.connection.lock().await;
        Ok(connection.pragma_query_value(None, "synchronous", |row| row.get(0))?)
    }

    pub(crate) fn sketches(&self) -> &Arc<sketch_db::ArenaMap> {
        &self.sketches
    }

    /// Whether both handles are the same open database. Each `open` owns its
    /// own connection, so two opens of one file are different databases and a
    /// lock refuses to jump between them.
    pub(crate) fn same_database(&self, other: &Database) -> bool {
        Arc::ptr_eq(&self.connection, &other.connection)
    }

    /// One stored sketch, parsed from its blob; `None` when the name has no
    /// row. A 2.5 payload is read through its archived shape on a read-only
    /// handle and refused on a writable one, naming the upgrade, rather than
    /// read as if it had a 3.0 header.
    pub async fn sketch_value(&self, name: &str) -> Result<Option<Sketch>> {
        let connection = self.connection.lock().await;
        match sketch_schema::load(&connection, name)? {
            Some(value) => Ok(Some(value)),
            None if self.read_only => sketch_schema::load_legacy(&connection, name),
            None => Ok(None),
        }
    }

    /// The sketches a 2.5 file left behind, moved aside by the upgrade: the
    /// name and the payload size. Empty when the file had none.
    pub async fn legacy_sketches(&self) -> Result<Vec<(String, i64)>> {
        let connection = self.connection.lock().await;
        sketch_schema::legacy(&connection)
    }

    /// None reserves the connection without opening a long-lived transaction.
    /// Some(true) starts IMMEDIATE; Some(false) starts DEFERRED.
    pub async fn session(&self, write: Option<bool>) -> Result<Session> {
        let db = self.clone();
        self.acquire(write, self.timeout, move |lease, _| {
            Ok(Session::root(lease, db))
        })
        .await
    }

    pub async fn session_with_timeout(
        &self,
        write: Option<bool>,
        timeout: Duration,
    ) -> Result<Session> {
        let db = self.clone();
        self.acquire(write, Some(timeout), move |lease, _| {
            Ok(Session::root(lease, db))
        })
        .await
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn operate<T: Send + 'static>(
        &self,
        write: bool,
        operation: impl FnOnce(&mut Connection, &Arc<AtomicBool>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        #[cfg(feature = "python")]
        let db = self.clone();
        self.acquire(
            write.then_some(true),
            self.timeout,
            move |mut lease, wait| {
                wait.run(|| {
                    let connection = lease.connection();
                    let result = operation(connection, &wait.cancelled).and_then(|value| {
                        if write {
                            check_cancel(&wait.cancelled)?;
                        }
                        Ok(value)
                    });
                    if write {
                        // Roll a failed write back here, in the blocking worker,
                        // so the next caller finds an idle connection instead of
                        // a lock held by the deferred rollback.
                        match &result {
                            #[cfg(feature = "python")]
                            Ok(_) => db.finish_sql(connection, "COMMIT")?,
                            #[cfg(not(feature = "python"))]
                            Ok(_) => connection.execute_batch("COMMIT")?,
                            Err(_) => {
                                let _ = connection.execute_batch("ROLLBACK");
                            }
                        }
                    }
                    result
                })
            },
        )
        .await
    }

    #[cfg(all(feature = "python", not(target_arch = "wasm32")))]
    fn finish_sql(&self, connection: &Connection, sql: &str) -> Result<()> {
        if sql == "COMMIT"
            && let Some(committed) = &self.memory_subscription_boundary
        {
            // Read the candidate boundary inside the transaction. Only publish
            // it after a successful commit, while still holding the lease.
            // This store orders synchronous registration against the commit:
            // readers cannot see the new rows until the lease is released.
            let boundary = channel_schema::boundary(connection)?;
            connection.execute_batch("COMMIT")?;
            committed.store(boundary, Ordering::Release);
            return Ok(());
        }
        Ok(connection.execute_batch(sql)?)
    }

    async fn acquire<T: Send + 'static, F>(
        &self,
        write: Option<bool>,
        timeout: Option<Duration>,
        mut acquired: F,
    ) -> Result<T>
    where
        F: FnOnce(Lease, &LockWait) -> Result<T> + Send + 'static,
    {
        // Every write reaches SQLite through a write session or a write
        // operation. Refuse here, before the connection is borrowed, so no
        // manager can start a transaction that SQLite would reject later.
        if write == Some(true) && self.read_only {
            return Err(Error::ReadOnly);
        }
        let cancellation = Cancellation::new();
        let wait = LockWait::new(timeout, &cancellation);
        let mut guard = if let Some(guard) = self.connection.try_lock_arc() {
            guard
        } else if let Some(timeout) = wait.remaining() {
            if timeout.is_zero() {
                return Err(Error::LockTimeout);
            }
            race(async { Ok(self.connection.lock_arc().await) }, async {
                wait_timeout(timeout).await;
                Err(Error::LockTimeout)
            })
            .await?
        } else {
            self.connection.lock_arc().await
        };
        loop {
            let attempt = wait.clone();
            let session_timeout = self.timeout;
            let write_cursors = self.write_cursors.clone();
            match work(move || {
                attempt.check_acquisition()?;
                if !guard.is_autocommit() {
                    return Err(Error::UnusableConnection);
                }
                if write.is_some() {
                    write_cursors.finish_statements(&mut guard, &attempt.cancelled)?;
                }
                let result = match write {
                    Some(true) => guard.execute_batch("BEGIN IMMEDIATE"),
                    Some(false) => guard.execute_batch("BEGIN DEFERRED"),
                    None => Ok(()),
                };
                match result.map_err(Error::from) {
                    Ok(()) => {
                        let lease = Lease {
                            guard: Some(guard),
                            transaction: write.is_some(),
                            sketch_journal: None,
                            #[cfg(not(target_arch = "wasm32"))]
                            timeout: session_timeout,
                        };
                        #[cfg(target_arch = "wasm32")]
                        let _ = session_timeout;
                        check_cancel(&attempt.cancelled)?;
                        Ok(Ok(acquired(lease, &attempt)?))
                    }
                    Err(Error::LockTimeout) => Ok(Err((guard, acquired))),
                    Err(error) => Err(error),
                }
            })
            .await?
            {
                Ok(result) => return Ok(result),
                Err(retry) => (guard, acquired) = retry,
            }
            wait.retry().await?;
        }
    }

    pub async fn transaction(&self) -> Result<Session> {
        self.session(Some(true)).await
    }
}

#[derive(Clone)]
struct LockWait {
    start: Instant,
    timeout: Option<Duration>,
    cancelled: Arc<AtomicBool>,
}

impl LockWait {
    fn new(timeout: Option<Duration>, cancellation: &Cancellation) -> Self {
        Self {
            start: Instant::now(),
            timeout,
            cancelled: cancellation.flag(),
        }
    }

    fn remaining(&self) -> Option<Duration> {
        self.timeout
            .map(|timeout| timeout.saturating_sub(self.start.elapsed()))
    }

    fn check_acquisition(&self) -> Result<()> {
        check_cancel(&self.cancelled)?;
        if self.timeout != Some(Duration::ZERO) && self.remaining() == Some(Duration::ZERO) {
            return Err(Error::LockTimeout);
        }
        Ok(())
    }

    async fn retry(&self) -> Result<()> {
        let interval = Duration::from_millis(if cfg!(target_arch = "wasm32") { 10 } else { 2 });
        let remaining = self.remaining().unwrap_or(interval);
        if remaining.is_zero() {
            return Err(Error::LockTimeout);
        }
        delay(remaining.min(interval)).await;
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn run<T>(&self, operation: impl FnOnce() -> Result<T>) -> Result<T> {
        // One synchronous SQLite call stack per worker. Clear the policy even
        // if a binding callback panics and Tokio reuses this blocking thread.
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                NATIVE_WAIT.take();
            }
        }
        NATIVE_WAIT.set(Some(self.clone()));
        let _reset = Reset;
        let result = operation();
        if matches!(result, Err(Error::LockTimeout)) {
            check_cancel(&self.cancelled)?;
        }
        result
    }
}

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    static NATIVE_WAIT: std::cell::RefCell<Option<LockWait>> = const {
        std::cell::RefCell::new(None)
    };
}

#[cfg(not(target_arch = "wasm32"))]
fn sqlite_busy(attempt: i32) -> bool {
    NATIVE_WAIT.with_borrow(|wait| {
        let Some(wait) = wait else { return false };
        let interval = Duration::from_millis(1 + attempt.clamp(0, 9) as u64);
        let remaining = wait.remaining().unwrap_or(interval);
        if remaining.is_zero() || wait.cancelled.load(Ordering::Acquire) {
            return false;
        }
        std::thread::sleep(remaining.min(interval));
        wait.remaining() != Some(Duration::ZERO) && !wait.cancelled.load(Ordering::Acquire)
    })
}

#[cfg(not(target_arch = "wasm32"))]
async fn open_native(
    path: String,
    timeout: Option<Duration>,
    synchronous: bool,
    read_only: Option<ReadOnlyMode>,
) -> Result<(Connection, Option<Arc<tempfile::TempDir>>)> {
    if let Some(mode) = read_only {
        return open_read_only_native(path, timeout, mode).await;
    }
    let cancellation = Cancellation::new();
    let wait = LockWait::new(timeout, &cancellation);
    let connection = work(move || {
        wait.check_acquisition()?;
        backup::check_existing_source(&path)?;
        let mut connection = Connection::open_with_flags(path, sql::open_flags())?;
        connection.busy_handler(Some(sqlite_busy))?;
        // SQLite can bypass its busy handler when switching journal modes.
        // Bootstrap has no user callbacks and can be safely retried from scratch.
        let mut retry = 0;
        loop {
            let result = wait.run(|| {
                let disk = connection.path().is_some_and(|path| !path.is_empty());
                if disk {
                    set_synchronous(&connection, synchronous, true)?;
                }
                if !initialize(&connection, false)? {
                    initialize(&connection, true)?;
                }
                if disk {
                    let mode: String =
                        connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
                    if mode != "wal" {
                        let mode: String =
                            connection
                                .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
                        if mode != "wal" {
                            return Err(Error::UnsupportedSchema(format!(
                                "cannot enable WAL (journal mode {mode})"
                            )));
                        }
                    }
                }
                Ok(())
            });
            match result {
                Ok(()) => return Ok(connection),
                Err(Error::LockTimeout) if sqlite_busy_with_wait(&wait, retry) => {
                    retry = (retry + 1).min(9);
                }
                Err(error) => return Err(error),
            }
        }
    })
    .await?;
    Ok((connection, None))
}

#[cfg(not(target_arch = "wasm32"))]
fn sqlite_busy_with_wait(wait: &LockWait, attempt: i32) -> bool {
    wait.run(|| Ok(sqlite_busy(attempt))).unwrap_or(false)
}

/// Open an existing file for reading without ever writing it. The default mode
/// is SQLite's own read-only connection, which takes shared locks and reads the
/// committed WAL; `Sealed` is the caller's explicit immutable contract. A 2.5
/// archive is copied through `VACUUM INTO` and upgraded in a temporary
/// directory, so the source and its sidecars stay byte-identical.
#[cfg(not(target_arch = "wasm32"))]
async fn open_read_only_native(
    path: String,
    timeout: Option<Duration>,
    mode: ReadOnlyMode,
) -> Result<(Connection, Option<Arc<tempfile::TempDir>>)> {
    work(move || {
        if path == ":memory:" || path.starts_with("file:") {
            return Err(Error::Invalid(
                "read_only needs a plain file path; :memory: and file: URIs have no file to open"
                    .into(),
            ));
        }
        let file = readable_file(&path)?;
        let timeout = timeout
            .unwrap_or(Duration::from_secs(5))
            .min(Duration::from_millis(i32::MAX as u64));
        let connection = match mode {
            ReadOnlyMode::Locked => open_locked(&file, timeout)?,
            ReadOnlyMode::Sealed => open_sealed(&file, timeout)?,
        };
        let complete = initialize(&connection, false).map_err(read_only_failure)?;
        if complete {
            return Ok((sql::configure_read_only(connection)?, None));
        }
        if !is_legacy_25(&connection)? {
            return Err(Error::UnsupportedSchema(
                "incomplete 3.0 schema: a table or index this core needs is missing; \
                 a 2.5 archive is the only incomplete file this open upgrades, and it \
                 does so in a private snapshot"
                    .into(),
            ));
        }
        let snapshot = snapshot_legacy(&connection)?;
        Ok((
            sql::configure_read_only(snapshot.0)?,
            Some(Arc::new(snapshot.1)),
        ))
    })
    .await
}

/// Resolve a plain path that must already be a regular file. Read-only never
/// creates a file, so a missing path keeps `NotFound` instead of SQLite's
/// generic `cannot open`.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn readable_file(path: &str) -> Result<std::path::PathBuf> {
    let candidate = std::path::PathBuf::from(path);
    if candidate.as_os_str().is_empty() {
        return Err(Error::Invalid(
            "read_only needs a nonempty file path".into(),
        ));
    }
    let canonical = std::fs::canonicalize(&candidate)?;
    let metadata = std::fs::metadata(&canonical)?;
    if !metadata.is_file() {
        return Err(Error::Invalid(format!(
            "read_only needs a regular file, not {}",
            candidate.display()
        )));
    }
    backup::require_single_link(&canonical)?;
    Ok(canonical)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn open_locked(file: &std::path::Path, timeout: Duration) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
    )
    .map_err(open_failure)?;
    connection.busy_timeout(timeout)?;
    Ok(connection)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn open_sealed(file: &std::path::Path, timeout: Duration) -> Result<Connection> {
    migrate::verify_immutable_contract(file)?;
    let uri = format!("file:{}?immutable=1", uri_path(file)?);
    let connection = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
    )
    .map_err(open_failure)?;
    connection.busy_timeout(timeout)?;
    Ok(connection)
}

/// Turn SQLite's read-only failures into beaver's typed errors. A read-only
/// open never retries with `immutable=1`: a busy lock, a journal that needs
/// recovery, a permission denial or a sidecar with the wrong type is reported.
///
/// SQLite names the cause itself: `SQLITE_READONLY_ROLLBACK` is the pager
/// saying the file needs its journal rolled back. The other `READONLY` siblings
/// are media failures (`_DIRECTORY`, `_CANTINIT`, `_CANTLOCK`, `_RECOVERY`), so
/// an empty journal, or a stale one SQLite ignores, is never reported as a
/// journal that needs recovery.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn open_failure(error: rusqlite::Error) -> Error {
    if let rusqlite::Error::SqliteFailure(code, message) = &error {
        let detail = message.clone().unwrap_or_else(|| format!("{code:?}"));
        match code.code {
            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => return Error::LockTimeout,
            ErrorCode::ReadOnly => return read_only_error(code.extended_code, detail),
            ErrorCode::CannotOpen => return Error::ReadOnlyUnavailable(detail),
            ErrorCode::NotADatabase => {
                return Error::UnsupportedSchema("file is not a SQLite database".into());
            }
            _ => {}
        }
    }
    Error::Sql(error)
}

/// Only SQLite's own "the journal must be rolled back" verdict is a hot
/// journal; every other read-only code is a missing shared snapshot.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn read_only_error(extended_code: i32, detail: String) -> Error {
    if extended_code == rusqlite::ffi::SQLITE_READONLY_ROLLBACK {
        Error::HotJournal(detail)
    } else {
        Error::ReadOnlyUnavailable(detail)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn read_only_failure(error: Error) -> Error {
    if let Error::Sql(sql) = &error {
        if let rusqlite::Error::SqliteFailure(code, message) = sql {
            let detail = message.clone().unwrap_or_else(|| format!("{code:?}"));
            match code.code {
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => {
                    return Error::LockTimeout;
                }
                ErrorCode::ReadOnly => return read_only_error(code.extended_code, detail),
                ErrorCode::CannotOpen => return Error::ReadOnlyUnavailable(detail),
                ErrorCode::NotADatabase => {
                    return Error::UnsupportedSchema("file is not a SQLite database".into());
                }
                _ => {}
            }
        }
    }
    error
}

/// The tables 2.5 wrote on every file. A file missing any of them is a partial
/// 3.0 file, not an archive, and is refused rather than completed by an
/// upgrade.
#[cfg(not(target_arch = "wasm32"))]
const LEGACY_25_TABLES: [&str; 16] = [
    "__beaver_blobs__",
    "__beaver_dicts__",
    "__beaver_documents__",
    "__beaver_edges__",
    "__beaver_field_index__",
    "__beaver_field_index_manifest__",
    "__beaver_fts_index__",
    "__beaver_lists__",
    "__beaver_lock_waiters__",
    "__beaver_logs__",
    "__beaver_priority_queues__",
    "__beaver_pubsub_log__",
    "__beaver_sketches__",
    "__beaver_trigrams__",
    "__beaver_vectors__",
    "__beaver_manager_versions__",
];

#[cfg(not(target_arch = "wasm32"))]
fn schema_table_count(connection: &Connection, names: &str) -> Result<i64> {
    Ok(connection.query_row(
        &format!("SELECT count(*) FROM sqlite_schema WHERE type='table' AND name IN ({names})"),
        [],
        |row| row.get(0),
    )?)
}

#[cfg(not(target_arch = "wasm32"))]
fn is_legacy_25(connection: &Connection) -> Result<bool> {
    let present = schema_table_count(
        connection,
        "'__beaver_blobs__','__beaver_dicts__','__beaver_documents__',
         '__beaver_edges__','__beaver_field_index__',
         '__beaver_field_index_manifest__','__beaver_fts_index__',
         '__beaver_lists__','__beaver_lock_waiters__','__beaver_logs__',
         '__beaver_priority_queues__','__beaver_pubsub_log__',
         '__beaver_sketches__','__beaver_trigrams__','__beaver_vectors__',
         '__beaver_manager_versions__'",
    )?;
    if present != LEGACY_25_TABLES.len() as i64 {
        return Ok(false);
    }
    let upgraded = schema_table_count(
        connection,
        "'__beaver_log_coverage__','__beaver_sketch_state__',
         '__beaver_sketches_v2__','__beaver_vector_calibration__',
         '__beaver_vector_config__','__beaver_vector_nodes__'",
    )?;
    Ok(upgraded == 0)
}

/// Copy a 2.5 archive through SQLite's own consistent backup (`VACUUM INTO`),
/// then upgrade only the copy. The source connection stays read-only, so a
/// live writer and its WAL are included exactly as a reader sees them.
#[cfg(not(target_arch = "wasm32"))]
fn snapshot_legacy(source: &Connection) -> Result<(Connection, tempfile::TempDir)> {
    let directory = tempfile::tempdir()?;
    let snapshot = directory.path().join("snapshot.db");
    source
        .execute("VACUUM INTO ?1", [snapshot.to_string_lossy().as_ref()])
        .map_err(open_failure)?;
    {
        let copy = Connection::open(&snapshot)?;
        copy.busy_timeout(Duration::from_secs(5))?;
        // The copy is writable and complete by construction: it was just made
        // from a source that passed `is_legacy_25`, and `write=true` creates
        // every missing table. A `false` here cannot happen, so it is not a
        // refusal path to leave unmeasured.
        initialize(&copy, true)?;
    }
    Ok((open_snapshot(&snapshot)?, directory))
}

#[cfg(not(target_arch = "wasm32"))]
fn open_snapshot(snapshot: &std::path::Path) -> Result<Connection> {
    let read = Connection::open_with_flags(
        snapshot,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
    )?;
    read.busy_timeout(Duration::from_secs(5))?;
    Ok(read)
}

/// Escape the three characters that SQLite's URI parser treats as structure.
/// The canonical path is absolute, so the result is a valid `file:` URI.
#[cfg(not(target_arch = "wasm32"))]
fn uri_path(file: &std::path::Path) -> Result<String> {
    let raw = file
        .to_str()
        .ok_or_else(|| Error::Invalid("database path is not valid UTF-8".into()))?;
    let mut encoded = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            _ => encoded.push(ch),
        }
    }
    Ok(encoded)
}

/// A committed WAL transaction is already durable at NORMAL; FULL adds a
/// filesystem sync per commit. Without WAL, as in OPFS's rollback journal,
/// NORMAL can leave a commit half written after a crash, so only the FULL
/// opt-in applies there. A connection with no file behind it keeps SQLite's own
/// default either way.
fn set_synchronous(connection: &Connection, synchronous: bool, wal: bool) -> Result<()> {
    if connection.path().is_none_or(|path| path.is_empty()) {
        return Ok(());
    }
    let level = match (synchronous, wal) {
        (true, _) => "FULL",
        (false, true) => "NORMAL",
        (false, false) => return Ok(()),
    };
    connection.pragma_update(None, "synchronous", level)?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
async fn delay(duration: Duration) {
    tokio::time::sleep(duration).await;
}

#[cfg(target_arch = "wasm32")]
async fn delay(duration: Duration) {
    futures_timer::Delay::new(duration).await;
}

async fn wait_timeout(timeout: Duration) {
    let start = Instant::now();
    loop {
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return;
        }
        // Browser timers accept at most a signed 32-bit millisecond interval.
        delay(remaining.min(Duration::from_secs(86_400))).await;
    }
}

fn initialize(connection: &Connection, write: bool) -> Result<bool> {
    const LEGACY: &str = "'beaver_blobs','beaver_collection_versions','beaver_collections',
        'beaver_dicts','beaver_edges','beaver_fts_index','beaver_lists','beaver_lock_waiters',
        'beaver_logs','beaver_manager_versions','beaver_priority_queues','beaver_pubsub_log',
        'beaver_sketches','beaver_trigrams','beaver_vector_change_log'";
    let behavior = if write {
        rusqlite::TransactionBehavior::Immediate
    } else {
        rusqlite::TransactionBehavior::Deferred
    };
    let transaction = rusqlite::Transaction::new_unchecked(connection, behavior)?;
    use rusqlite::OptionalExtension;
    let legacy: Option<String> = transaction
        .query_row(
            &format!("SELECT name FROM sqlite_schema WHERE type='table' AND lower(name) IN ({LEGACY}) LIMIT 1"),
            [],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(name) = legacy {
        return Err(Error::LegacySchema(name));
    }
    let version: i64 = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if !matches!(version, 0 | 1) {
        return Err(Error::UnsupportedSchema(format!("user_version {version}")));
    }
    let app_id: i64 = transaction.pragma_query_value(None, "application_id", |row| row.get(0))?;
    if app_id != 0 {
        return Err(Error::UnsupportedSchema(format!("application_id {app_id}")));
    }
    let lists_available = list_schema::initialize(&transaction, write)?;
    let table_type: Option<String> = transaction
        .query_row(
            "SELECT type FROM sqlite_schema WHERE name='__beaver_dicts__' COLLATE NOCASE",
            [],
            |row| row.get(0),
        )
        .optional()?;
    match table_type.as_deref() {
        Some("table") => {}
        Some(_) => return Err(Error::UnsupportedSchema("dictionary is not a table".into())),
        None if !write => return Ok(false),
        None => transaction.execute_batch(
            "CREATE TABLE __beaver_dicts__(
             dict_name TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
             expires_at REAL, PRIMARY KEY(dict_name,key))",
        )?,
    }
    {
        let mut statement = transaction.prepare(
            "SELECT name, upper(type), \"notnull\", pk, hidden
             FROM pragma_table_xinfo('__beaver_dicts__') ORDER BY cid",
        )?;
        let mut columns = statement.query([])?;
        for (name, kind, required, pk) in [
            ("dict_name", "TEXT", 1, 1),
            ("key", "TEXT", 1, 2),
            ("value", "TEXT", 1, 0),
            ("expires_at", "REAL", 0, 0),
        ] {
            let compatible = if let Some(row) = columns.next()? {
                row.get::<_, String>(0)? == name
                    && row.get::<_, String>(1)? == kind
                    && row.get::<_, i64>(2)? == required
                    && row.get::<_, i64>(3)? == pk
                    && row.get::<_, i64>(4)? == 0
            } else {
                false
            };
            if !compatible {
                return Err(Error::UnsupportedSchema(
                    "unexpected dictionary columns".into(),
                ));
            }
        }
        if columns.next()?.is_some() {
            return Err(Error::UnsupportedSchema(
                "unexpected dictionary columns".into(),
            ));
        }
    }
    let expected_index: bool = transaction
        .query_row(
            "SELECT count(*)=2 AND
         sum(CASE WHEN (entry.seqno=0 AND entry.name='dict_name')
                    OR (entry.seqno=1 AND entry.name='key') THEN 1 ELSE 0 END)=2 AND
         sum(CASE WHEN entry.coll='BINARY' AND entry.desc=0 THEN 1 ELSE 0 END)=2
         FROM pragma_index_list('__beaver_dicts__') AS idx,
              pragma_index_xinfo(idx.name) AS entry
         WHERE idx.origin='pk' AND entry.key=1",
            [],
            |row| row.get::<_, Option<bool>>(0),
        )?
        .unwrap_or(false);
    let has_triggers: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema
         WHERE type='trigger' AND tbl_name='__beaver_dicts__' COLLATE NOCASE)",
        [],
        |row| row.get(0),
    )?;
    if !expected_index || has_triggers {
        return Err(Error::UnsupportedSchema(
            "unexpected dictionary index or trigger".into(),
        ));
    }
    if !lists_available
        || !queue_schema::initialize(&transaction, write)?
        || !log_schema::initialize(&transaction, write)?
        || !blob_schema::initialize(&transaction, write)?
        || !graph_schema::initialize(&transaction, write)?
        || !lock_schema::initialize(&transaction, write)?
        || !docs_schema::initialize(&transaction, write)?
        || !vectors_schema::initialize(&transaction, write)?
        || !sketch_schema::initialize(&transaction, write)?
        || !channel_schema::initialize(&transaction, write)?
    {
        return Ok(false);
    }
    if version == 0 {
        if !write {
            return Ok(false);
        }
        transaction.pragma_update(None, "user_version", 1)?;
    }
    transaction.commit()?;
    Ok(true)
}

struct Lease {
    guard: Option<MutexGuardArc<Connection>>,
    transaction: bool,
    sketch_journal: Option<Arc<sketch_db::SketchJournal>>,
    #[cfg(not(target_arch = "wasm32"))]
    timeout: Option<Duration>,
}

impl Lease {
    fn connection(&mut self) -> &mut Connection {
        self.guard
            .as_deref_mut()
            .expect("live lease owns its guard")
    }

    fn open_connection(&mut self) -> Result<&mut Connection> {
        let transaction = self.transaction;
        let connection = self.connection();
        if transaction && connection.is_autocommit() {
            return Err(Error::SessionClosed);
        }
        Ok(connection)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Only Drop takes the guard, transferring it to deferred rollback if needed.
        let guard = self.guard.take().expect("live lease owns its guard");
        let journal = self.sketch_journal.take();
        if guard.is_autocommit() {
            if self.transaction {
                if let Some(journal) = journal {
                    journal.restore();
                }
            }
            return;
        }
        let rollback = move || {
            let _ = guard.execute_batch("ROLLBACK");
            if let Some(journal) = journal {
                journal.restore();
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(rollback);
            return;
        }
        rollback();
    }
}

type SharedLease = Mutex<Option<Lease>>;

#[derive(Clone)]
enum Scope {
    Root(Arc<SharedLease>),
    Nested(Weak<SharedLease>, Arc<AtomicBool>),
    Borrowed(Weak<SharedLease>),
}

#[derive(Clone)]
pub struct Session {
    scope: Scope,
    db: Database,
    journal: Arc<sketch_db::SketchJournal>,
}

impl Session {
    fn root(mut lease: Lease, db: Database) -> Self {
        let journal = Arc::new(sketch_db::SketchJournal::new());
        lease.sketch_journal = Some(journal.clone());
        Self {
            scope: Scope::Root(Arc::new(Mutex::new(Some(lease)))),
            db,
            journal,
        }
    }

    /// Whether this scope currently holds an open SQLite transaction.
    pub async fn in_transaction(&self) -> Result<bool> {
        self.run(|connection, _| Ok(!connection.is_autocommit()))
            .await
    }

    /// A 2.5-style reentrant scope. Only the root can commit or roll back.
    pub async fn nested(&self) -> Result<Self> {
        let lease = self.shared()?;
        self.run(|connection, _| {
            if connection.is_autocommit() {
                return Err(Error::Invalid("nested scope requires a transaction".into()));
            }
            Ok(())
        })
        .await?;
        Ok(Self {
            scope: Scope::Nested(Arc::downgrade(&lease), Arc::new(AtomicBool::new(false))),
            db: self.db.clone(),
            journal: self.journal.clone(),
        })
    }

    fn borrowed(&self) -> Self {
        let scope = match &self.scope {
            Scope::Root(lease) => Scope::Borrowed(Arc::downgrade(lease)),
            _ => return self.clone(),
        };
        Self {
            scope,
            db: self.db.clone(),
            journal: self.journal.clone(),
        }
    }

    pub(crate) fn journal(&self) -> &Arc<sketch_db::SketchJournal> {
        &self.journal
    }

    /// The database that owns this session. A lock uses it after the session
    /// commits or rolls back, so the row keeps its logical owner.
    pub(crate) fn database(&self) -> Database {
        self.db.clone()
    }

    /// Whether this scope still owns a lease. A finished or dropped session
    /// answers false without dispatching a blocking operation.
    pub(crate) fn is_open(&self) -> bool {
        self.shared()
            .map(|lease| lease.lock().map(|guard| guard.is_some()).unwrap_or(false))
            .unwrap_or(false)
    }

    pub(crate) fn with_open_lease<T>(&self, operation: impl FnOnce() -> T) -> Result<T> {
        let lease = self.shared()?;
        let mut locked = lease.lock().map_err(|_| Error::UnusableConnection)?;
        let lease = locked.as_mut().ok_or(Error::SessionClosed)?;
        lease.open_connection()?;
        Ok(operation())
    }

    /// One sketch whose writes join this transaction. A rollback restores the
    /// in-memory arena as it was, so a later add cannot resurrect the writes.
    pub fn sketch(&self, name: &str, options: SketchOptions) -> Result<SketchStore> {
        SketchStore::open(
            self.db.clone(),
            crate::operation::Owner::Session(self.borrowed()),
            name,
            options,
        )
    }

    fn shared(&self) -> Result<Arc<SharedLease>> {
        match &self.scope {
            Scope::Root(lease) => Ok(lease.clone()),
            Scope::Borrowed(lease) => lease.upgrade().ok_or(Error::SessionClosed),
            Scope::Nested(lease, closed) if !closed.load(Ordering::Acquire) => {
                lease.upgrade().ok_or(Error::SessionClosed)
            }
            Scope::Nested(..) => Err(Error::SessionClosed),
        }
    }

    pub async fn finish(&self, commit: bool) -> Result<()> {
        if let Scope::Nested(_, closed) = &self.scope {
            if closed.swap(true, Ordering::AcqRel) {
                return Err(Error::SessionClosed);
            }
            return Ok(());
        }
        let inner = self.shared()?;
        let journal = self.journal.clone();
        let cancellation = Cancellation::new();
        let flag = cancellation.flag();
        #[cfg(all(feature = "python", not(target_arch = "wasm32")))]
        let db = self.db.clone();
        work(move || {
            let mut lease = inner
                .lock()
                .map_err(|_| Error::UnusableConnection)?
                .take()
                .ok_or(Error::SessionClosed)?;
            let transaction = lease.transaction;
            #[cfg(not(target_arch = "wasm32"))]
            let wait = LockWait {
                start: Instant::now(),
                timeout: lease.timeout,
                cancelled: flag.clone(),
            };
            let connection = lease.connection();
            if transaction && connection.is_autocommit() {
                return if commit {
                    Err(Error::SessionClosed)
                } else {
                    Ok(())
                };
            }
            if !connection.is_autocommit() {
                check_cancel(&flag)?;
                let sql = if commit { "COMMIT" } else { "ROLLBACK" };
                #[cfg(all(feature = "python", not(target_arch = "wasm32")))]
                wait.run(|| db.finish_sql(connection, sql))?;
                #[cfg(all(not(feature = "python"), not(target_arch = "wasm32")))]
                wait.run(|| Ok(connection.execute_batch(sql)?))?;
                #[cfg(target_arch = "wasm32")]
                connection.execute_batch(sql)?;
            }
            lease.sketch_journal = None;
            if commit {
                journal.clear();
            } else {
                journal.restore();
            }
            Ok(())
        })
        .await
    }

    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection, &Arc<AtomicBool>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let inner = self.shared()?;
        let cancellation = Cancellation::new();
        let flag = cancellation.flag();
        work(move || {
            let mut locked = inner.lock().map_err(|_| Error::UnusableConnection)?;
            let lease = locked.as_mut().ok_or(Error::SessionClosed)?;
            check_cancel(&flag)?;
            let transaction = lease.transaction;
            #[cfg(not(target_arch = "wasm32"))]
            let wait = LockWait {
                start: Instant::now(),
                timeout: lease.timeout,
                cancelled: flag.clone(),
            };
            let connection = lease.open_connection()?;
            #[cfg(not(target_arch = "wasm32"))]
            let result = wait.run(|| operation(connection, &flag));
            #[cfg(target_arch = "wasm32")]
            let result = operation(connection, &flag);
            if transaction && connection.is_autocommit() {
                return result.and(Err(Error::SessionClosed));
            }
            result
        })
        .await
    }
}

struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    fn flag(&self) -> Arc<AtomicBool> {
        self.0.clone()
    }
}

impl Drop for Cancellation {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn check_cancel(flag: &AtomicBool) -> Result<()> {
    if flag.load(Ordering::Acquire) {
        return Err(Error::Cancelled);
    }
    Ok(())
}

#[cfg(all(feature = "python", not(target_arch = "wasm32")))]
mod python;
#[cfg(all(feature = "python", not(target_arch = "wasm32")))]
mod python_runtime;
#[cfg(target_arch = "wasm32")]
mod web;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod durability_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod list_coverage_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod migrate_coverage_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod readonly_coverage_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod sketch_coverage_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod sql_coverage_tests;
mod vector_graph_tests;
