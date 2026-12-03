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
//!
//! # Owner policy
//!
//! One `Lock` is one logical owner. Cloning shares that owner, exactly as
//! cloning a 2.5 manager does, so two tasks that should contend must each
//! create their own handle (`Database::lock` and `Session::lock` mint a new
//! waiter id every time). The Python binding puts one native handle per task
//! behind each `AsyncBeaverLock`, so a shared Python object is still two
//! owners.
//!
//! Re-scoping keeps the waiter id and is refused when the target belongs to a
//! different database or when an operation on the handle is in flight: the
//! scope a wait started with never moves under it. A nonowner's `renew` and
//! `release` match no row and leave the owner's row alone. A task or process
//! that exits while holding leaves a lease that the next waiter reaps once its
//! TTL expires; a cancelled wait removes its own row on drop.

use crate::{Database, Error, Result, Session, check_cancel, delay, operation::Owner};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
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

/// One handle on one named lock, holding one logical owner.
///
/// Cloning shares the owner, the waiter id and the acquired flag. A caller
/// that wants two tasks to contend creates one handle per task; the Python
/// binding does that behind one `AsyncBeaverLock`. See the module's owner
/// policy.
#[derive(Clone)]
pub struct Lock {
    scope: Arc<Mutex<Scoped>>,
    fallback: Database,
    name: String,
    waiter_id: String,
    options: LockOptions,
    expires_at: Arc<AtomicU64>,
}

struct Scoped {
    owner: Owner,
    /// Operations that started and have not finished. A re-scope is refused
    /// while one is in flight.
    busy: usize,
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
const FRONT: &str = "SELECT expires_at FROM (
                         SELECT waiter_id, expires_at FROM __beaver_lock_waiters__
                         WHERE lock_name=? ORDER BY rowid ASC LIMIT 1
                     ) WHERE waiter_id=?";
const PRESENT: &str = "SELECT EXISTS(SELECT 1 FROM __beaver_lock_waiters__
                       WHERE lock_name=? AND waiter_id=?)";
const RENEW: &str = "UPDATE __beaver_lock_waiters__ SET expires_at=?
                     WHERE lock_name=? AND waiter_id=? AND expires_at >= ?";

impl Lock {
    fn new(owner: Owner, fallback: Database, name: &str, options: LockOptions) -> Result<Self> {
        if name.is_empty() {
            return Err(Error::Invalid("lock name must be nonempty".into()));
        }
        Ok(Self {
            scope: Arc::new(Mutex::new(Scoped { owner, busy: 0 })),
            fallback,
            name: name.into(),
            waiter_id: waiter_id(),
            options,
            expires_at: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Whether this handle has a locally known, unexpired lease. An external
    /// clear or a transaction rollback may invalidate it before its deadline.
    pub fn acquired(&self) -> bool {
        now().is_ok_and(|now| f64::from_bits(self.expires_at.load(Ordering::Acquire)) > now)
    }

    /// Join `session` for the next operation while keeping this handle's waiter
    /// id. This is how a lock acquired outside a transaction is released inside
    /// one, with the release rolling back if the transaction does.
    ///
    /// A session that belongs to another database is refused: moving the owner
    /// there would write into a file that never held its row. A re-scope while
    /// an operation on this handle is in flight is refused too.
    pub fn in_session(&self, session: &Session) -> Result<()> {
        if !self.fallback.same_database(&session.database()) {
            return Err(Error::Invalid(
                "lock cannot join a session from another database".into(),
            ));
        }
        self.rebind(Owner::Session(session.borrowed()))
    }

    /// Return this handle to the database scope while keeping its waiter id,
    /// for the calls that follow a transaction. A different database is
    /// refused, as is a re-scope while an operation is in flight.
    pub fn in_database(&self, database: &Database) -> Result<()> {
        if !self.fallback.same_database(database) {
            return Err(Error::Invalid(
                "lock cannot move to another database".into(),
            ));
        }
        self.rebind(Owner::Database(database.clone()))
    }

    #[cfg(feature = "python")]
    pub(crate) fn options(&self) -> LockOptions {
        self.options
    }

    fn rebind(&self, owner: Owner) -> Result<()> {
        let mut scoped = self
            .scope
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if scoped.busy > 0 {
            return Err(Error::Invalid(
                "lock is busy: cannot re-scope while an operation is in flight".into(),
            ));
        }
        scoped.owner = owner;
        Ok(())
    }

    /// Capture the scope for one operation and keep the handle marked busy
    /// until the returned guard drops. The whole await of an operation runs
    /// against the captured owner, so a later re-scope cannot redirect it.
    fn begin(&self) -> (Owner, InFlight) {
        let mut scoped = self
            .scope
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        scoped.busy += 1;
        (
            live_owner(&scoped.owner, &self.fallback),
            InFlight(self.scope.clone()),
        )
    }

    /// Acquire with the options the factory installed.
    pub async fn acquire(&self, block: bool) -> Result<bool> {
        self.acquire_with(self.options, block).await
    }

    /// Acquire with per-call overrides. The first poll claims the row in one
    /// short transaction; `block=false` leaves the queue when it is not first.
    pub async fn acquire_with(&self, options: LockOptions, block: bool) -> Result<bool> {
        // Capture the owner once; a re-scope cannot move the scope under the
        // wait, and is refused until this operation ends.
        let (owner, _in_flight) = self.begin();
        // Time spent reserving SQLite counts toward the wait deadline.
        // The wall clock for the lease is sampled inside the writer.
        let start = Instant::now();

        // A zero timeout retains the released one-probe behavior.
        #[cfg(not(target_arch = "wasm32"))]
        let mut registration = Registration::new(owner.clone(), &self.name, &self.waiter_id);
        let deadline = options
            .timeout
            .filter(|timeout| block && !timeout.is_zero());
        let initial = self
            .claim(&owner, options.lock_ttl, start, deadline)
            .await?;
        let result = async {
            let expiry = match initial {
                Some(expiry) => Some(expiry),
                None if block => self.wait(&owner, options, start).await?,
                None => None,
            };
            self.revalidate(&owner, expiry).await
        }
        .await;
        if let Ok(Some(expiry)) = result {
            self.expires_at.store(expiry.to_bits(), Ordering::Release);
            #[cfg(not(target_arch = "wasm32"))]
            registration.disarm();
            return Ok(true);
        }
        self.remove(&owner).await?;
        self.expires_at.store(0, Ordering::Release);
        #[cfg(not(target_arch = "wasm32"))]
        registration.disarm();
        result.map(|_| false)
    }

    pub(crate) fn check_internal_owner(&self, c: &Connection, name: &str) -> Result<()> {
        if self.name == name
            && live_front(c, name, now()?)?.is_some_and(|(id, _)| id == self.waiter_id)
        {
            return Ok(());
        }
        Err(Error::LockTimeout)
    }

    async fn revalidate(&self, owner: &Owner, expiry: Option<f64>) -> Result<Option<f64>> {
        let Some(expiry) = expiry else {
            return Ok(None);
        };
        let name = self.name.clone();
        let waiter_id = self.waiter_id.clone();
        let live = owner
            .operate(false, move |c, _| {
                Ok(live_front(c, &name, now()?)?
                    .filter(|(id, _)| id == &waiter_id)
                    .map(|(_, deadline)| deadline))
            })
            .await?;
        let checked_at = now()?;
        Ok(live
            .filter(|deadline| *deadline >= expiry)
            .filter(|deadline| *deadline > checked_at))
    }

    /// Run one manager write under this fresh handle. Cancellation during
    /// acquisition, the write or release still schedules waiter cleanup.
    pub(crate) async fn run<T>(
        &self,
        block: bool,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        #[cfg(not(target_arch = "wasm32"))]
        let mut registration = {
            let (owner, _) = self.begin();
            Registration::new(owner, &self.name, &self.waiter_id)
        };
        if !self.acquire(block).await? {
            #[cfg(not(target_arch = "wasm32"))]
            registration.disarm();
            return Err(Error::LockTimeout);
        }
        let result = operation.await;
        self.release().await?;
        #[cfg(not(target_arch = "wasm32"))]
        registration.disarm();
        result
    }

    /// Extend this handle's lease. `None` keeps the factory's `lock_ttl`.
    /// Returns `false` when the row is gone, even if the local flag was set by
    /// a transaction that later rolled back.
    pub async fn renew(&self, lock_ttl: Option<Duration>) -> Result<bool> {
        let (owner, _in_flight) = self.begin();
        let ttl = lock_ttl.unwrap_or(self.options.lock_ttl);
        let name = self.name.clone();
        let waiter_id = self.waiter_id.clone();
        let renewed = owner
            .operate(true, move |c, _| {
                let now = now()?;
                if !live_front(c, &name, now)?.is_some_and(|(id, _)| id == waiter_id) {
                    return Ok(None);
                }
                let expires_at = now + ttl.as_secs_f64();
                let updated = c
                    .prepare_cached(RENEW)?
                    .execute(params![expires_at, name, waiter_id, now])?;
                Ok((updated > 0).then_some(expires_at))
            })
            .await?;
        let renewed = self.revalidate(&owner, renewed).await?;
        self.expires_at
            .store(renewed.map_or(0, f64::to_bits), Ordering::Release);
        Ok(renewed.is_some())
    }

    /// Delete this handle's row. Releasing a handle that holds nothing is a
    /// no-op, and a delete that fails is reported instead of pretending the
    /// row was released. Another owner's row is never matched.
    pub async fn release(&self) -> Result<()> {
        let (owner, _in_flight) = self.begin();
        remove(&owner, &self.name, &self.waiter_id).await?;
        self.expires_at.store(0, Ordering::Release);
        Ok(())
    }

    /// Delete every waiter for this name, including other handles.
    /// Returns whether any row was deleted and clears this handle's flag.
    pub async fn clear(&self) -> Result<bool> {
        let (owner, _in_flight) = self.begin();
        let name = self.name.clone();
        let count = owner
            .operate(true, move |c, _| Ok(c.execute(CLEAR, [name])?))
            .await?;
        self.expires_at.store(0, Ordering::Release);
        Ok(count > 0)
    }

    async fn wait(
        &self,
        owner: &Owner,
        options: LockOptions,
        start: Instant,
    ) -> Result<Option<f64>> {
        loop {
            if options
                .timeout
                .is_some_and(|timeout| start.elapsed() >= timeout)
            {
                return Ok(None);
            }
            if owner.in_transaction().await? {
                return Err(cannot_wait_in_transaction());
            }
            delay(jitter(options.poll_interval)).await;
            let name = self.name.clone();
            let waiter_id = self.waiter_id.clone();
            let poll = owner
                .operate(true, move |c, flag| {
                    check_cancel(flag)?;
                    if options
                        .timeout
                        .is_some_and(|timeout| start.elapsed() >= timeout)
                    {
                        return Ok(Probe::Gone);
                    }
                    match probe(c, &name, &waiter_id)? {
                        Probe::Front(_) => {
                            Ok(Probe::Front(grant(c, &name, &waiter_id, options.lock_ttl)?))
                        }
                        other => Ok(other),
                    }
                })
                .await?;
            match poll {
                Probe::Front(expiry) => return Ok(Some(expiry)),
                Probe::Gone => return Ok(None),
                Probe::Waiting => {}
            }
        }
    }

    /// Register the candidate and check the front under the SQLite writer.
    async fn claim(
        &self,
        owner: &Owner,
        ttl: Duration,
        start: Instant,
        deadline: Option<Duration>,
    ) -> Result<Option<f64>> {
        let name = self.name.clone();
        let waiter_id = self.waiter_id.clone();
        owner
            .operate(true, move |c, flag| {
                check_cancel(flag)?;
                if deadline.is_some_and(|timeout| start.elapsed() >= timeout) {
                    return Ok(None);
                }
                claim(c, &name, &waiter_id, ttl)
            })
            .await
    }

    async fn remove(&self, owner: &Owner) -> Result<()> {
        remove(owner, &self.name, &self.waiter_id).await
    }
}

/// Delete one owner's row. A handle that matches nothing is a no-op, so a
/// nonowner cannot remove a holder's row.
async fn remove(owner: &Owner, name: &str, waiter_id: &str) -> Result<()> {
    let name = name.to_owned();
    let waiter_id = waiter_id.to_owned();
    owner
        .operate(true, move |c, _| {
            c.execute(REMOVE, params![name, waiter_id])?;
            Ok(())
        })
        .await
}

/// The session when it is still alive, else the database it came from. A
/// committed transaction closes its borrowed session but not the row.
fn live_owner(owner: &Owner, fallback: &Database) -> Owner {
    if let Owner::Session(session) = owner
        && !session.is_open()
    {
        return Owner::Database(fallback.clone());
    }
    owner.clone()
}

/// Keeps the handle busy for as long as one operation runs.
struct InFlight(Arc<Mutex<Scoped>>);

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut scoped = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        scoped.busy = scoped.busy.saturating_sub(1);
    }
}

enum Probe {
    Front(f64),
    Gone,
    Waiting,
}

/// Poll once. Expired rows go first, then this handle looks at the front.
fn probe(c: &Connection, name: &str, waiter_id: &str) -> Result<Probe> {
    expire(c, name)?;
    if !present(c, name, waiter_id)? {
        return Ok(Probe::Gone);
    }
    if let Some(expiry) = front_expiry(c, name, waiter_id)? {
        Ok(Probe::Front(expiry))
    } else {
        Ok(Probe::Waiting)
    }
}

/// First poll of an acquire. If this handle has no row it joins the queue and
/// the same transaction reports whether it is at the front. Reusing a row from
/// an earlier scope keeps one logical owner instead of inserting a duplicate.
fn claim(c: &Connection, name: &str, waiter_id: &str, ttl: Duration) -> Result<Option<f64>> {
    expire(c, name)?;
    if present(c, name, waiter_id)? {
        return front_expiry(c, name, waiter_id);
    }
    let requested_at = now()?;
    insert(
        c,
        name,
        waiter_id,
        requested_at,
        requested_at + ttl.as_secs_f64(),
    )?;
    if front_expiry(c, name, waiter_id)?.is_some() {
        return Ok(Some(grant(c, name, waiter_id, ttl)?));
    }
    Ok(None)
}

fn grant(c: &Connection, name: &str, waiter_id: &str, ttl: Duration) -> Result<f64> {
    let granted_at = now()?;
    let expiry = granted_at + ttl.as_secs_f64();
    c.prepare_cached(RENEW)?
        .execute(params![expiry, name, waiter_id, granted_at])?;
    Ok(expiry)
}

const LIVE_FRONT: &str = "SELECT waiter_id, expires_at FROM __beaver_lock_waiters__
                         WHERE lock_name=? AND expires_at>? ORDER BY rowid LIMIT 1";

fn live_front(c: &Connection, name: &str, now: f64) -> Result<Option<(String, f64)>> {
    let mut statement = c.prepare_cached(LIVE_FRONT)?;
    Ok(statement
        .query_row(params![name, now], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?)
}

fn cannot_wait_in_transaction() -> Error {
    Error::Invalid("cannot wait for a lock inside an open transaction".into())
}

const INTERNAL_OPTIONS: LockOptions = LockOptions {
    timeout: Some(Duration::from_secs(5)),
    lock_ttl: Duration::from_secs(5),
    poll_interval: Duration::from_millis(5),
};

enum WriteAttempt<T, F> {
    Done(T),
    Waiting(F),
}

/// Use the SQLite writer as the internal lease only when nobody is queued.
#[cfg(feature = "python")]
pub(crate) async fn internal_try_write(
    owner: &Owner,
    kind: &str,
    namespace: &str,
    operation: impl FnOnce(&Connection, &std::sync::atomic::AtomicBool) -> Result<()> + Send + 'static,
) -> Result<bool> {
    let name = format!("__internal_lock__{kind}__{namespace}");
    owner
        .operate(true, move |c, flag| {
            if live_front(c, &name, now()?)?.is_some() {
                return Ok(false);
            }
            operation(c, flag)?;
            Ok(true)
        })
        .await
}

/// A single write can use SQLite's writer as its lease while the released
/// queue is empty. On contention, register in that same transaction and wait
/// outside it. Run the operation only while first in line under the writer.
pub(crate) async fn internal_write<T: Send + 'static>(
    owner: &Owner,
    kind: &str,
    namespace: &str,
    operation: impl FnOnce(&Connection, &std::sync::atomic::AtomicBool) -> Result<T> + Send + 'static,
) -> Result<T> {
    let lock_name = format!("__internal_lock__{kind}__{namespace}");
    let waiter = waiter_id();
    let start = Instant::now();
    let in_transaction = owner.in_transaction().await?;
    let block = !matches!(owner, Owner::Database(db) if db.timeout == Some(Duration::ZERO));
    let mut queued = false;
    let mut operation = operation;
    #[cfg(not(target_arch = "wasm32"))]
    let mut registration = Registration::new(owner.clone(), &lock_name, &waiter);
    loop {
        let name = lock_name.clone();
        let id = waiter.clone();
        let attempt = owner
            .operate(true, move |c, flag| {
                check_cancel(flag)?;
                let stamp = now()?;
                if queued
                    && INTERNAL_OPTIONS
                        .timeout
                        .is_some_and(|timeout| start.elapsed() >= timeout)
                {
                    return Err(Error::LockTimeout);
                }
                let front = live_front(c, &name, stamp)?;
                if queued {
                    if front.as_ref().is_some_and(|(front, _)| front == &id) {
                        let result = operation(c, flag)?;
                        c.prepare_cached(REMOVE)?.execute(params![name, id])?;
                        return Ok(WriteAttempt::Done(result));
                    }
                    if !c
                        .prepare_cached(LIVE_WAITER)?
                        .exists(params![name, id, stamp])?
                    {
                        return Err(Error::LockTimeout);
                    }
                } else if front.is_none() {
                    return operation(c, flag).map(WriteAttempt::Done);
                } else if block {
                    if in_transaction {
                        return Err(cannot_wait_in_transaction());
                    }
                    insert(
                        c,
                        &name,
                        &id,
                        stamp,
                        stamp + INTERNAL_OPTIONS.lock_ttl.as_secs_f64(),
                    )?;
                } else {
                    return Err(Error::LockTimeout);
                }
                Ok(WriteAttempt::Waiting(operation))
            })
            .await;
        match attempt {
            Ok(WriteAttempt::Done(result)) => {
                #[cfg(not(target_arch = "wasm32"))]
                registration.disarm();
                return Ok(result);
            }
            Ok(WriteAttempt::Waiting(pending)) => {
                queued = true;
                operation = pending;
            }
            Err(error) => {
                if queued {
                    remove(owner, &lock_name, &waiter).await?;
                }
                #[cfg(not(target_arch = "wasm32"))]
                registration.disarm();
                return Err(error);
            }
        }
        delay(jitter(INTERNAL_OPTIONS.poll_interval)).await;
    }
}

const LIVE_WAITER: &str = "SELECT 1 FROM __beaver_lock_waiters__
                           WHERE lock_name=? AND waiter_id=? AND expires_at>?";

fn expire(c: &Connection, name: &str) -> Result<()> {
    c.prepare_cached(EXPIRE)?.execute(params![name, now()?])?;
    Ok(())
}

fn present(c: &Connection, name: &str, waiter_id: &str) -> Result<bool> {
    Ok(c.prepare_cached(PRESENT)?
        .query_row(params![name, waiter_id], |row| row.get(0))?)
}

fn front_expiry(c: &Connection, name: &str, waiter_id: &str) -> Result<Option<f64>> {
    Ok(c.prepare_cached(FRONT)?
        .query_row(params![name, waiter_id], |row| row.get(0))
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
/// cancelled Python future or a `select!` loser is. It remembers the owner the
/// wait started with, so a later re-scope cannot send the cleanup elsewhere.
/// Best effort: the row also expires after its TTL. Native and Python only; the
/// browser binding is a later slice.
#[cfg(not(target_arch = "wasm32"))]
struct Registration {
    owner: Owner,
    name: String,
    waiter_id: String,
    armed: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl Registration {
    fn new(owner: Owner, name: &str, waiter_id: &str) -> Self {
        Self {
            owner,
            name: name.into(),
            waiter_id: waiter_id.into(),
            armed: true,
        }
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
        let owner = self.owner.clone();
        let name = self.name.clone();
        let waiter_id = self.waiter_id.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = remove(&owner, &name, &waiter_id).await;
            });
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lock_coverage_tests.rs"]
mod coverage_tests;
