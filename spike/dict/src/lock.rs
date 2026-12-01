//! Cross-process locks in the released `__beaver_lock_waiters__` table.
//!
//! One row per waiting handle. A handle inserts itself, then polls the front
//! of the queue by `rowid`; each poll is its own short write transaction, so
//! the async wait never holds a SQLite transaction across a sleep. Expired
//! rows are deleted by the next poll, which is how a crashed holder releases
//! the queue. Only the owner's waiver id is used for `renew` and `release`, so
//! two handles cannot release each other's row.
//!
//! The waiter id is the logical owner. It survives a scope change: a handle
//! created from a transaction can be released or renewed after that
//! transaction commits, and a handle can be re-scoped with `in_session` or
//! `in_database` without losing its row. `release` and `renew` read
//! the row instead of trusting a local flag, so a release that rolls back with
//! its transaction can be repeated with the same handle.

use crate::{Database, Error, Result, Session, check_cancel, delay, operation::Owner};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use web_time::{Instant, SystemTime, UNIX_EPOCH};

/// The settings a lock keeps for calls that do not override them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockOptions {
    /// How long `acquire` waits for the front of the queue; `None` waits until
    /// the lock is acquired or the caller cancels.
    pub timeout: Option<Duration>,
    /// The lease written for this handle, and the default `renew` length.
    pub lock_ttl: Duration,
    /// How long a waiter sleeps between polls. A small deterministic jitter
    /// keeps same-process waiters from polling in lockstep.
    pub poll_interval: Duration,
}

impl Default for LockOptions {
    fn default() -> Self {
        Self {
            timeout: None,
            lock_ttl: Duration::from_secs(60),
            poll_interval: Duration::from_millis(100),
        }
    }
}

/// One handle on one named lock. Cloning shares the acquired state, the waiter
/// id and the current scope, as cloning a `BeaverDB` manager does in 2.5.
#[derive(Clone)]
pub struct Lock {
    owner: Arc<Mutex<Owner>>,
    fallback: Database,
    name: String,
    waiter_id: String,
    options: LockOptions,
    acquired: Arc<AtomicBool>,
}

impl Database {
    pub fn lock(&self, name: &str) -> Result<Lock> {
        self.lock_with(name, LockOptions::default())
    }

    pub fn lock_with(&self, name: &str, options: LockOptions) -> Result<Lock> {
        Lock::new(Owner::Database(self.clone()), self.clone(), name, options)
    }
}

impl Session {
    pub fn lock(&self, name: &str) -> Result<Lock> {
        self.lock_with(name, LockOptions::default())
    }

    pub fn lock_with(&self, name: &str, options: LockOptions) -> Result<Lock> {
        Lock::new(
            Owner::Session(self.borrowed()),
            self.database(),
            name,
            options,
        )
    }
}

const INSERT: &str = "INSERT INTO __beaver_lock_waiters__
                      (lock_name, waiter_id, requested_at, expires_at)
                      VALUES (?,?,?,?)";
const REMOVE: &str = "DELETE FROM __beaver_lock_waiters__
                      WHERE lock_name=? AND waiter_id=?";
const CLEAR: &str = "DELETE FROM __beaver_lock_waiters__ WHERE lock_name=?";
const EXPIRE: &str = "DELETE FROM __beaver_lock_waiters__
                      WHERE lock_name=? AND expires_at < ?";
const FRONT: &str = "SELECT waiter_id FROM __beaver_lock_waiters__
                     WHERE lock_name=? ORDER BY rowid ASC LIMIT 1";
const PRESENT: &str = "SELECT EXISTS(SELECT 1 FROM __beaver_lock_waiters__
                       WHERE lock_name=? AND waiter_id=?)";
const RENEW: &str = "UPDATE __beaver_lock_waiters__ SET expires_at=?
                     WHERE lock_name=? AND waiter_id=?";

impl Lock {
    fn new(owner: Owner, fallback: Database, name: &str, options: LockOptions) -> Result<Self> {
        if name.is_empty() {
            return Err(Error::Invalid("lock name must be nonempty".into()));
        }
        Ok(Self {
            owner: Arc::new(Mutex::new(owner)),
            fallback,
            name: name.into(),
            waiter_id: waiter_id(),
            options,
            acquired: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Whether this handle believes it holds the lock. A `clear()` from
    /// another handle does not flip this flag, exactly as in 2.5.
    pub fn acquired(&self) -> bool {
        self.acquired.load(Ordering::Acquire)
    }

    /// Join `session` for the next operation while keeping this handle's waiter
    /// id. This is how a lock acquired outside a transaction is released inside
    /// one, with the release rolling back if the transaction does.
    #[cfg_attr(not(feature = "python"), allow(dead_code))]
    pub(crate) fn in_session(&self, session: &Session) {
        self.rebind(Owner::Session(session.borrowed()));
    }

    /// Return this handle to the database scope while keeping its waiter id.
    #[cfg_attr(not(feature = "python"), allow(dead_code))]
    pub(crate) fn in_database(&self, database: &Database) {
        self.rebind(Owner::Database(database.clone()));
    }

    #[cfg(feature = "python")]
    pub(crate) fn options(&self) -> LockOptions {
        self.options
    }

    fn rebind(&self, owner: Owner) {
        *self
            .owner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = owner;
    }

    fn scoped(&self) -> Owner {
        self.owner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// The session when it is still alive, else the database it came from.
    /// A committed transaction closes its borrowed session but not the row.
    fn live_owner(&self) -> Owner {
        let owner = self.scoped();
        if let Owner::Session(session) = &owner
            && !session.is_open()
        {
            return Owner::Database(self.fallback.clone());
        }
        owner
    }

    /// Acquire with the options the factory installed.
    pub async fn acquire(&self, block: bool) -> Result<bool> {
        self.acquire_with(self.options, block).await
    }

    /// Acquire with per-call overrides. The first poll claims the row in one
    /// short transaction; `block=false` leaves the queue when it is not first.
    pub async fn acquire_with(&self, options: LockOptions, block: bool) -> Result<bool> {
        // 2.5 stamps the request before the insert, so time spent claiming
        // counts toward the caller's timeout.
        let start = Instant::now();
        let requested_at = now()?;
        let expires_at = requested_at + options.lock_ttl.as_secs_f64();

        match self.claim(requested_at, expires_at).await? {
            Probe::Front => {
                self.acquired.store(true, Ordering::Release);
                return Ok(true);
            }
            // 2.5 checks the deadline after the poll, so a free lock is taken
            // even with `timeout=0`; only a waiter reaches the checks below.
            Probe::Waiting => {}
            Probe::Gone => return Ok(false),
        }

        if !block {
            self.remove().await?;
            return Ok(false);
        }
        if let Some(timeout) = options.timeout
            && start.elapsed() > timeout
        {
            self.remove().await?;
            return Ok(false);
        }
        // A blocking wait inside an open transaction would hold a write
        // transaction across the sleep and prevent the holder from releasing
        // it. Refuse loudly instead of deadlocking.
        if self.live_owner().in_transaction().await? {
            self.remove().await?;
            return Err(Error::Invalid(
                "cannot wait for a lock inside an open transaction".into(),
            ));
        }

        #[cfg(not(target_arch = "wasm32"))]
        let mut registration = Registration::new(self.clone());

        match self.wait(options, start).await {
            Ok(true) => {
                self.acquired.store(true, Ordering::Release);
                #[cfg(not(target_arch = "wasm32"))]
                registration.disarm();
                Ok(true)
            }
            Ok(false) => {
                self.remove().await?;
                #[cfg(not(target_arch = "wasm32"))]
                registration.disarm();
                Ok(false)
            }
            Err(error) => {
                self.remove().await?;
                #[cfg(not(target_arch = "wasm32"))]
                registration.disarm();
                Err(error)
            }
        }
    }

    /// Extend this handle's lease. `None` keeps the factory's `lock_ttl`.
    /// Returns `false` when the row is gone, even if the local flag was set by
    /// a transaction that later rolled back.
    pub async fn renew(&self, lock_ttl: Option<Duration>) -> Result<bool> {
        let ttl = lock_ttl.unwrap_or(self.options.lock_ttl);
        let expires_at = now()? + ttl.as_secs_f64();
        let name = self.name.clone();
        let waiter_id = self.waiter_id.clone();
        let renewed = self
            .live_owner()
            .operate(true, move |c, _| {
                Ok(c.prepare_cached(RENEW)?
                    .execute(params![expires_at, name, waiter_id])?
                    > 0)
            })
            .await?;
        self.acquired.store(renewed, Ordering::Release);
        Ok(renewed)
    }

    /// Delete this handle's row. Releasing a handle that holds nothing is a
    /// no-op, and a delete that fails is reported instead of pretending the
    /// row was released.
    pub async fn release(&self) -> Result<()> {
        self.remove().await?;
        self.acquired.store(false, Ordering::Release);
        Ok(())
    }

    /// Delete every waiter for this name, including other handles.
    /// Returns whether any row was deleted and clears this handle's flag.
    pub async fn clear(&self) -> Result<bool> {
        let name = self.name.clone();
        let count = self
            .live_owner()
            .operate(true, move |c, _| Ok(c.execute(CLEAR, [name])?))
            .await?;
        self.acquired.store(false, Ordering::Release);
        Ok(count > 0)
    }

    async fn wait(&self, options: LockOptions, start: Instant) -> Result<bool> {
        loop {
            match self.probe().await? {
                Probe::Front => return Ok(true),
                Probe::Gone => return Ok(false),
                Probe::Waiting => {}
            }
            // 2.5 checks the deadline after the poll.
            if let Some(timeout) = options.timeout
                && start.elapsed() > timeout
            {
                return Ok(false);
            }
            if self.live_owner().in_transaction().await? {
                return Err(Error::Invalid(
                    "cannot wait for a lock inside an open transaction".into(),
                ));
            }
            delay(jitter(options.poll_interval)).await;
        }
    }

    async fn claim(&self, requested_at: f64, expires_at: f64) -> Result<Probe> {
        let name = self.name.clone();
        let waiter_id = self.waiter_id.clone();
        self.live_owner()
            .operate(true, move |c, flag| {
                check_cancel(flag)?;
                claim(c, &name, &waiter_id, requested_at, expires_at)
            })
            .await
    }

    async fn probe(&self) -> Result<Probe> {
        let name = self.name.clone();
        let waiter_id = self.waiter_id.clone();
        self.live_owner()
            .operate(true, move |c, flag| {
                check_cancel(flag)?;
                probe(c, &name, &waiter_id)
            })
            .await
    }

    async fn remove(&self) -> Result<()> {
        let name = self.name.clone();
        let waiter_id = self.waiter_id.clone();
        self.live_owner()
            .operate(true, move |c, _| {
                c.execute(REMOVE, params![name, waiter_id])?;
                Ok(())
            })
            .await
    }
}

enum Probe {
    Front,
    Gone,
    Waiting,
}

/// Poll once. Expired rows go first, then this handle looks at the front.
fn probe(c: &Connection, name: &str, waiter_id: &str) -> Result<Probe> {
    expire(c, name)?;
    if !present(c, name, waiter_id)? {
        return Ok(Probe::Gone);
    }
    if front(c, name)?.as_deref() == Some(waiter_id) {
        Ok(Probe::Front)
    } else {
        Ok(Probe::Waiting)
    }
}

/// First poll of an acquire. If this handle has no row it joins the queue and
/// the same transaction reports whether it is at the front. Reusing a row from
/// an earlier scope keeps one logical owner instead of inserting a duplicate.
fn claim(
    c: &Connection,
    name: &str,
    waiter_id: &str,
    requested_at: f64,
    expires_at: f64,
) -> Result<Probe> {
    expire(c, name)?;
    if !present(c, name, waiter_id)? {
        insert(c, name, waiter_id, requested_at, expires_at)?;
    }
    if front(c, name)?.as_deref() == Some(waiter_id) {
        Ok(Probe::Front)
    } else {
        Ok(Probe::Waiting)
    }
}

fn expire(c: &Connection, name: &str) -> Result<()> {
    c.prepare_cached(EXPIRE)?.execute(params![name, now()?])?;
    Ok(())
}

fn present(c: &Connection, name: &str, waiter_id: &str) -> Result<bool> {
    Ok(c.prepare_cached(PRESENT)?
        .query_row(params![name, waiter_id], |row| row.get(0))?)
}

fn front(c: &Connection, name: &str) -> Result<Option<String>> {
    Ok(c.prepare_cached(FRONT)?
        .query_row([name], |row| row.get(0))
        .optional()?)
}

fn insert(
    c: &Connection,
    name: &str,
    waiter_id: &str,
    requested_at: f64,
    expires_at: f64,
) -> Result<()> {
    let mut stamp = requested_at;
    let mut collisions = 0;
    loop {
        match c
            .prepare_cached(INSERT)?
            .execute(params![name, waiter_id, stamp, expires_at])
        {
            Ok(1) => return Ok(()),
            Ok(_) => return Err(Error::Invalid("lock waiter was not inserted".into())),
            // The released primary key is `(lock_name, requested_at)`. Two
            // handles can stamp the same wall-clock float; nudge the later
            // one instead of failing, since order comes from `rowid`.
            Err(rusqlite::Error::SqliteFailure(code, _))
                if code.code == rusqlite::ErrorCode::ConstraintViolation && collisions < 3 =>
            {
                collisions += 1;
                stamp = f64::from_bits(stamp.to_bits().wrapping_add(1));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn now() -> Result<f64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| Error::Invalid(error.to_string()))
        .map(|elapsed| elapsed.as_secs_f64())
}

fn jitter(interval: Duration) -> Duration {
    static TICKS: AtomicU64 = AtomicU64::new(0);
    let tick = TICKS.fetch_add(1, Ordering::Relaxed) % 41;
    interval.mul_f64(0.9 + tick as f64 / 200.0)
}

fn waiter_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = now()
        .map(|seconds| seconds as u128 * 1_000_000_000)
        .unwrap_or(0) as u64;
    #[cfg(not(target_arch = "wasm32"))]
    let origin = std::process::id();
    #[cfg(target_arch = "wasm32")]
    let origin = 0;
    format!("pid:{origin}:id:{nanos:016x}{counter:016x}")
}

/// Removes the waiter row if `acquire` is dropped before it finishes, as a
/// cancelled Python future or a `select!` loser is. Best effort: the row also
/// expires after its TTL. Native and Python only; the browser binding is a
/// later slice.
#[cfg(not(target_arch = "wasm32"))]
struct Registration {
    lock: Lock,
    armed: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl Registration {
    fn new(lock: Lock) -> Self {
        Self { lock, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for Registration {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let lock = self.lock.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = lock.remove().await;
            });
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lock_coverage_tests.rs"]
mod coverage_tests;
