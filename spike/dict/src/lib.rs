//! Async dictionary storage sharing Beaver 2.5's SQLite format.
mod dictionary;
mod format;
mod json;
mod security;

pub use dictionary::{Dictionary, ItemCursor, ItemPage, PageSize, SetEntry};
pub use format::{Format, LoadStrategy, StagedOutput};
pub use json::{deserialize_json_value, parse_json, parse_json_slice};

use async_lock::{Mutex as AsyncMutex, MutexGuardArc};
use futures_lite::future::race;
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
    #[error("missing key: {0}")]
    Missing(String),
    #[error("{0}")]
    Invalid(String),
    #[error("ttl_seconds must be finite and positive")]
    InvalidTtl,
    #[error("reserved dictionary namespace: {0}")]
    ReservedNamespace(String),
    #[error("unsupported database format: {0}")]
    UnsupportedSchema(String),
    #[error("legacy Beaver table: {0}")]
    LegacySchema(String),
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
    #[error("database lock timed out or its snapshot became stale")]
    LockTimeout,
    #[error("session closed")]
    SessionClosed,
    #[error("operation canceled")]
    Cancelled,
    #[error("SQLite connection could not be returned to autocommit")]
    UnusableConnection,
    #[error("database worker failed: {0}")]
    Worker(String),
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => Self::LockTimeout,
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

#[derive(Clone)]
pub struct Database {
    connection: Arc<AsyncMutex<Connection>>,
    timeout: Duration,
}

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

impl Database {
    pub async fn open(path: String) -> Result<Self> {
        Self::open_with_timeout(path, DEFAULT_TIMEOUT).await
    }

    pub async fn open_with_timeout(path: String, timeout: Duration) -> Result<Self> {
        let connection = work(move || {
            let connection = Connection::open(path)?;
            connection.busy_timeout(timeout.min(Duration::from_millis(i32::MAX as u64)))?;
            initialize(&connection)?;
            // Explicit transaction acquisition retries asynchronously on both targets.
            connection.busy_timeout(Duration::ZERO)?;
            Ok(connection)
        })
        .await?;
        Ok(Self {
            connection: Arc::new(AsyncMutex::new(connection)),
            timeout,
        })
    }

    /// None reserves the connection without opening a long-lived transaction.
    /// Some(true) starts IMMEDIATE; Some(false) starts DEFERRED.
    pub async fn session(&self, write: Option<bool>) -> Result<Session> {
        self.session_with_timeout(write, self.timeout).await
    }

    pub async fn session_with_timeout(
        &self,
        write: Option<bool>,
        timeout: Duration,
    ) -> Result<Session> {
        let start = Instant::now();
        let mut guard = if let Some(guard) = self.connection.try_lock_arc() {
            guard
        } else {
            if timeout.is_zero() {
                return Err(Error::LockTimeout);
            }
            race(async { Ok(self.connection.lock_arc().await) }, async {
                wait_timeout(timeout).await;
                Err(Error::LockTimeout)
            })
            .await?
        };
        loop {
            let (returned, began) = work(move || {
                if !guard.is_autocommit() {
                    return Err(Error::UnusableConnection);
                }
                let result = match write {
                    Some(true) => guard.execute_batch("BEGIN IMMEDIATE"),
                    Some(false) => guard.execute_batch("BEGIN DEFERRED"),
                    None => Ok(()),
                };
                match result.map_err(Error::from) {
                    Ok(()) => Ok((None, Some(Session::root(guard, write.is_some())))),
                    Err(Error::LockTimeout) => Ok((Some(guard), None)),
                    Err(error) => Err(error),
                }
            })
            .await?;
            if let Some(session) = began {
                return Ok(session);
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(Error::LockTimeout);
            }
            guard = returned.ok_or(Error::UnusableConnection)?;
            delay(remaining.min(Duration::from_millis(10))).await;
        }
    }

    pub async fn transaction(&self) -> Result<Session> {
        self.session(Some(true)).await
    }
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

fn initialize(connection: &Connection) -> Result<()> {
    const LEGACY: &str = "'beaver_blobs','beaver_collection_versions','beaver_collections',
        'beaver_dicts','beaver_edges','beaver_fts_index','beaver_lists','beaver_lock_waiters',
        'beaver_logs','beaver_manager_versions','beaver_priority_queues','beaver_pubsub_log',
        'beaver_sketches','beaver_trigrams','beaver_vector_change_log'";
    let transaction =
        rusqlite::Transaction::new_unchecked(connection, rusqlite::TransactionBehavior::Immediate)?;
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
    if version == 0 {
        transaction.pragma_update(None, "user_version", 1)?;
    }
    transaction.commit()?;
    Ok(())
}

struct Lease {
    guard: Option<MutexGuardArc<Connection>>,
    transaction: bool,
}

impl Lease {
    fn connection(&mut self) -> Result<&mut Connection> {
        self.guard.as_deref_mut().ok_or(Error::SessionClosed)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(guard) = self.guard.take() else {
            return;
        };
        if guard.is_autocommit() {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(move || {
                let _ = guard.execute_batch("ROLLBACK");
            });
            return;
        }
        let _ = guard.execute_batch("ROLLBACK");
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
pub struct Session(Scope);

impl Session {
    fn root(guard: MutexGuardArc<Connection>, transaction: bool) -> Self {
        Self(Scope::Root(Arc::new(Mutex::new(Some(Lease {
            guard: Some(guard),
            transaction,
        })))))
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
        Ok(Self(Scope::Nested(
            Arc::downgrade(&lease),
            Arc::new(AtomicBool::new(false)),
        )))
    }

    fn borrowed(&self) -> Self {
        match &self.0 {
            Scope::Root(lease) => Self(Scope::Borrowed(Arc::downgrade(lease))),
            _ => self.clone(),
        }
    }

    fn shared(&self) -> Result<Arc<SharedLease>> {
        match &self.0 {
            Scope::Root(lease) => Ok(lease.clone()),
            Scope::Borrowed(lease) => lease.upgrade().ok_or(Error::SessionClosed),
            Scope::Nested(lease, closed) if !closed.load(Ordering::Acquire) => {
                lease.upgrade().ok_or(Error::SessionClosed)
            }
            Scope::Nested(..) => Err(Error::SessionClosed),
        }
    }

    pub async fn finish(&self, commit: bool) -> Result<()> {
        if let Scope::Nested(_, closed) = &self.0 {
            if closed.swap(true, Ordering::AcqRel) {
                return Err(Error::SessionClosed);
            }
            return Ok(());
        }
        let inner = self.shared()?;
        let cancellation = Cancellation::new();
        let flag = cancellation.flag();
        work(move || {
            let mut lease = inner
                .lock()
                .map_err(|_| Error::UnusableConnection)?
                .take()
                .ok_or(Error::SessionClosed)?;
            let transaction = lease.transaction;
            let connection = lease.connection()?;
            if transaction && connection.is_autocommit() {
                return Err(Error::SessionClosed);
            }
            if !connection.is_autocommit() {
                check_cancel(&flag)?;
                connection.execute_batch(if commit { "COMMIT" } else { "ROLLBACK" })?;
            }
            Ok(())
        })
        .await
    }

    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection, &AtomicBool) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let inner = self.shared()?;
        let cancellation = Cancellation::new();
        let flag = cancellation.flag();
        work(move || {
            let mut locked = inner.lock().map_err(|_| Error::UnusableConnection)?;
            let lease = locked.as_mut().ok_or(Error::SessionClosed)?;
            check_cancel(&flag)?;
            let transaction = lease.transaction;
            let connection = lease.connection()?;
            if transaction && connection.is_autocommit() {
                return Err(Error::SessionClosed);
            }
            let result = operation(connection, &flag);
            if transaction && connection.is_autocommit() {
                locked.take();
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
