//! Events over the released `__events_<topic>__` channel.
//!
//! 2.5 built the event bus on an ordinary channel
//! (`beaver/events.py:63-73`): `emit` published a pydantic `Event` envelope
//! (`id`, `event`, `payload`, `timestamp`) and one dispatch task per manager
//! consumed the channel and called the registered callbacks. The table, the
//! channel name and the envelope are the released contract, so this module
//! owns only the topic mapping, envelope validation and the typed stream over
//! the existing [`Channel`] hub.
//!
//! # Two layers
//!
//! * [`Events`] is the bus: `emit` writes one envelope, `attach` registers a
//!   callback, `dispatch` delivers rows to the registered callbacks, and
//!   `close` stops the bus. A `Database` caches one bus per topic, so two
//!   `db.events(topic)` handles share one callback registry; the registry is
//!   not rebuilt per handle.
//! * [`EventStream`] is the low-level stream: a live channel subscription that
//!   yields [`EventRecord`]s one at a time. A host with its own dispatcher (the
//!   Python wheel, the JS binding) keeps using it and never touches the
//!   registry.
//!
//! # Semantics
//!
//! * `emit` appends one envelope through the [`Owner`] path: a database
//!   handle commits it, a transaction handle joins the caller's transaction.
//!   A rollback removes the row and nothing is delivered. An explicit `emit`
//!   error reaches the caller.
//! * An automatic mutation event also joins its mutation's transaction, so a
//!   successful write keeps the released commit/rollback visibility. Its write
//!   is best effort, as 2.5's `try/except` was: an event-only statement failure
//!   is rolled back to its own savepoint and the mutation commits. A
//!   database-wide failure is not swallowed.
//! * `attach` registers the callback and awaits the channel subscription
//!   before it returns, so an `emit` after `await attach(...)` is preserved
//!   even when the [`Events::dispatch`] driver starts later. Events published
//!   before `attach` are history, not delivery; the registration boundary is
//!   the channel's wall-clock instant and inherits the clock-rollback limits
//!   recorded for #83.
//! * `dispatch` is a future the caller drives (spawn it on native, spawn it
//!   locally on WASM). It holds a weak reference to the bus: when the last
//!   [`Events`] handle drops, the driver returns and the subscription
//!   unregisters. It never holds the connection lock while a callback runs.
//! * A callback that returns an error or panics is reported through the
//!   optional failure handler and skipped; the bus keeps delivering. Dispatch
//!   iterates a snapshot, so a callback may call `off` on itself or another
//!   handler without skipping the next entry.
//! * [`Events::attach`] registers a synchronous callback and
//!   [`Events::attach_async`] registers a future-returning one. An async
//!   callback is awaited in place, in registration order, so a slow callback
//!   delays the next one; a host that wants concurrency spawns a task from a
//!   synchronous callback. An async callback error is reported and the next
//!   callback still runs; a panic in the future is caught at its `poll`
//!   boundary on unwind-capable targets, at the same boundary as a sync
//!   panic, so the next callback and later messages still run. On a
//!   `panic = "abort"` target (the WASM probe, for one) the panic aborts the
//!   host before any handler can report it, as it does for every panic there.
//!   Cancelling the driver drops the future with the bus; cancellation is a
//!   drop, not a panic, and is not swallowed.
//! * A malformed envelope is an error for the row that carries it. It is
//!   consumed, so the next `next` makes progress; the dispatcher reports it and
//!   continues, so one bad producer cannot silence a bus.
//! * `close` marks the bus closed, unregisters the subscription and wakes the
//!   driver. `emit` and `attach` then fail with [`Error::BusClosed`] and write
//!   nothing; `close` is idempotent.
//!
//! The bus is local-only, unbounded and has no replay, exactly as the channel
//! slice decided (#81, C2). No schema is created or changed here.

use crate::{Channel, Database, Error, Result, Session, Subscription};
use async_lock::{Mutex as AsyncMutex, OnceCell};
use rusqlite::Connection;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fmt,
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll},
};

/// The prefix 2.5 gives the channel that carries one topic's events.
pub const CHANNEL_PREFIX: &str = "__events_";

/// The buses one open database owns. A weak entry, so the cache never keeps a
/// bus alive by itself: the user's [`Events`] handles own it, and the driver
/// only borrows it.
pub(crate) type BusCache = Mutex<HashMap<String, Weak<Bus>>>;

type SyncCallback = Arc<dyn Fn(&EventRecord) -> Result<()> + Send + Sync>;
type AsyncCallback = Arc<dyn Fn(EventRecord) -> BoxFuture<'static, Result<()>> + Send + Sync>;
type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type FailureHandler = Arc<dyn Fn(&EventFailure) + Send + Sync>;

/// One registry entry: the synchronous callback `attach` takes, or the
/// future-returning one `attach_async` takes.
#[derive(Clone)]
enum Callback {
    Sync(SyncCallback),
    Async(AsyncCallback),
}

/// One event bus. Cloning it, or asking the same database for the same topic,
/// addresses the same registry; the low-level [`EventStream`] stays separate.
#[derive(Clone)]
pub struct Events {
    bus: Arc<Bus>,
}

/// One delivered envelope with the fields 2.5's `Event` model carries.
///
/// `id` and `timestamp` are the envelope's, not the channel row's. A released
/// producer always writes both; a row that omits one gets the same defaults a
/// released reader fills in: a fresh UUID hex for `id`, the read instant for
/// `timestamp`. A present but wrongly typed field is an error, as it is for
/// the released reader. `raw` is the exact row text.
#[derive(Debug, Clone, PartialEq)]
pub struct EventRecord {
    pub topic: String,
    pub event: String,
    pub id: String,
    pub timestamp: f64,
    pub payload: Value,
    pub raw: String,
}

impl EventRecord {
    /// The payload decoded as the caller's type. A payload that does not fit
    /// is an error for that callback, not for the bus.
    pub fn payload_as<T: DeserializeOwned>(&self) -> Result<T> {
        Ok(serde_json::from_value(self.payload.clone())?)
    }
}

/// What the bus reports when a callback or an envelope fails. It carries text,
/// not the original error, so it is `Send` across a host's reporter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventFailure {
    pub topic: String,
    pub event: Option<String>,
    pub message: String,
}

impl fmt::Display for EventFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.event {
            Some(event) => write!(
                formatter,
                "event dispatch for {:?} ({:?}) failed: {}",
                self.topic, event, self.message
            ),
            None => write!(
                formatter,
                "event dispatch for {:?} failed: {}",
                self.topic, self.message
            ),
        }
    }
}

impl std::error::Error for EventFailure {}

/// The handle `attach` returns. `off` removes exactly that registration and is
/// idempotent: a second call, or one whose bus was dropped, does nothing. A
/// dropped handler does not detach by itself, as in 2.5.
pub struct EventHandler {
    bus: Weak<Bus>,
    event: String,
    id: u64,
    closed: AtomicBool,
}

impl EventHandler {
    /// The event name this handler was attached to.
    pub fn event(&self) -> &str {
        &self.event
    }

    /// Whether `off` already ran.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Remove this one registration. Idempotent and safe from inside a
    /// callback: dispatch iterates a snapshot, so the current event still
    /// reaches the callbacks that were registered when it started.
    pub fn off(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(bus) = self.bus.upgrade() {
            bus.remove(&self.event, self.id);
        }
    }
}

impl fmt::Debug for EventHandler {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EventHandler")
            .field("event", &self.event)
            .field("id", &self.id)
            .field("closed", &self.is_closed())
            .finish()
    }
}

impl Database {
    /// The event bus for `topic`, publishing and listening on
    /// `__events_<topic>__`. Two calls with the same topic from the same
    /// database share one registry; a closed bus is replaced by a fresh one.
    pub fn events(&self, topic: &str) -> Result<Events> {
        let channel = channel_name(topic)?;
        // 2.5 emitted a mutation's event only when the manager's bus had been
        // created in the writing process (`beaver/manager.py:216-225`). The
        // registered fact is what an automatic mutation checks, so a mutation
        // with no bus open pays one set lookup and writes no row.
        self.channels().activate(&channel);
        let mut cache = lock(&self.events);
        if let Some(bus) = cache.get(topic).and_then(Weak::upgrade)
            && !bus.closed.load(Ordering::Acquire)
        {
            return Ok(Events { bus });
        }
        let bus = Arc::new(Bus::new(self.channel(&channel)?, topic));
        cache.insert(topic.into(), Arc::downgrade(&bus));
        Ok(Events { bus })
    }
}

impl Session {
    /// The event bus for `topic`, scoped to this transaction. It is not cached:
    /// `emit` joins the transaction and `attach` is refused while it is open,
    /// as `Channel::listen` is.
    pub fn events(&self, topic: &str) -> Result<Events> {
        let channel = channel_name(topic)?;
        self.database().channels().activate(&channel);
        Ok(Events {
            bus: Arc::new(Bus::new(self.channel(&channel)?, topic)),
        })
    }
}

impl Events {
    /// The topic this bus addresses, without the channel prefix.
    pub fn topic(&self) -> &str {
        &self.bus.topic
    }

    /// The channel that carries this bus's rows.
    pub fn channel(&self) -> &Channel {
        &self.bus.channel
    }

    /// Whether `close` ran. A closed bus refuses `emit` and `attach`.
    pub fn is_closed(&self) -> bool {
        self.bus.closed.load(Ordering::Acquire)
    }

    /// How many callback and envelope failures the bus reported.
    pub fn failures(&self) -> u64 {
        self.bus.failures.load(Ordering::Relaxed)
    }

    /// Install the sink for callback errors, panics and malformed envelopes.
    /// Without one, the bus still isolates the failure and only counts it.
    /// The handler runs on the dispatch driver, never while a lock is held.
    pub fn set_failure_handler<F>(&self, handler: F)
    where
        F: Fn(&EventFailure) + Send + Sync + 'static,
    {
        *lock(&self.bus.reporter) = Some(Arc::new(handler));
    }

    /// Append one envelope and return it with the `id` and `timestamp` it was
    /// written with. A transaction handle joins the caller's transaction; a
    /// database handle commits it before this returns.
    pub async fn emit<T>(&self, event: &str, payload: &T) -> Result<EventRecord>
    where
        T: Serialize + ?Sized,
    {
        self.bus.check_open()?;
        let envelope = Envelope {
            id: new_id()?,
            event,
            payload,
            timestamp: wallclock()?,
        };
        let raw = serde_json::to_string(&envelope)?;
        let record = parse_envelope(&raw, &self.bus.topic)?;
        self.bus.channel.publish_raw(&raw).await?;
        Ok(record)
    }

    /// Append one already-serialized envelope and return the channel row's
    /// timestamp. The text is validated first so a caller cannot put a row on
    /// the bus that every listener would fail to parse; the stored text is the
    /// caller's, byte for byte, so a 2.5 producer's envelope keeps its `id`.
    pub async fn emit_raw(&self, envelope: &str) -> Result<f64> {
        self.bus.check_open()?;
        parse_envelope(envelope, &self.bus.topic)?;
        self.bus.channel.publish_raw(envelope).await
    }

    /// Register `callback` for `event` and return its handle. The channel
    /// subscription is live when this returns, so a later `emit` is preserved
    /// even if the [`Events::dispatch`] driver has not started yet.
    /// Registering the same closure twice creates two registrations; the
    /// returned handles identify them.
    pub async fn attach<F>(&self, event: &str, callback: F) -> Result<EventHandler>
    where
        F: Fn(&EventRecord) -> Result<()> + Send + Sync + 'static,
    {
        self.attach_callback(event, Callback::Sync(Arc::new(callback)))
            .await
    }

    /// Register a callback that returns a future for `event`.
    ///
    /// Dispatch awaits it in place, after the synchronous callbacks that were
    /// registered before it and before the ones that follow; an async
    /// callback may write to the database and emit further events. The record
    /// is cloned for the callback, so the future owns what it reads. An error
    /// is reported like a synchronous callback's and the next callback still
    /// runs. A panic while building the future, or while polling it, is
    /// reported and isolated: the next callback and later messages still run.
    /// `catch_unwind` cannot catch a `panic = "abort"` target (WASM), where the
    /// host aborts before dispatch can report.
    pub async fn attach_async<F, Fut>(&self, event: &str, callback: F) -> Result<EventHandler>
    where
        F: Fn(EventRecord) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.attach_callback(
            event,
            Callback::Async(Arc::new(move |record| Box::pin(callback(record)))),
        )
        .await
    }

    async fn attach_callback(&self, event: &str, callback: Callback) -> Result<EventHandler> {
        self.bus.check_open()?;
        let id = self.bus.register(event, callback);
        if let Err(error) = self.bus.subscribe().await {
            self.bus.remove(event, id);
            return Err(error);
        }
        Ok(EventHandler {
            bus: Arc::downgrade(&self.bus),
            event: event.into(),
            id,
            closed: AtomicBool::new(false),
        })
    }

    /// Remove the registration the handler names. The same as
    /// [`EventHandler::off`], kept on the bus for parity with the released
    /// `detach`.
    pub async fn detach(&self, handler: &EventHandler) {
        handler.off();
    }

    /// Register a live low-level subscription. Events published after this
    /// call are delivered; older history is not replayed. Refused inside an
    /// open transaction on the same handle.
    pub async fn subscribe(&self) -> Result<EventStream> {
        self.bus.check_open()?;
        let subscription = self.bus.channel.listen().await?;
        Ok(EventStream {
            subscription,
            topic: self.bus.topic.clone(),
        })
    }

    /// The driver that delivers rows to the registered callbacks. It is a
    /// plain future: spawn it once on the caller's runtime and keep an
    /// [`Events`] handle alive; it returns `Ok(())` after `close` or after the
    /// last handle drops, and a read failure is reported and returned. Dropping the future
    /// before it returns (a cancelled task) closes the bus instead of leaving
    /// its subscription registered. A second driver on one bus is refused.
    pub fn dispatch(&self) -> impl Future<Output = Result<()>> + Send + 'static {
        let bus = Arc::downgrade(&self.bus);
        async move { run(bus).await }
    }

    /// Stop the bus: close the subscription, wake the driver and refuse later
    /// `emit`/`attach`. Idempotent and synchronous, like `Subscription::close`.
    pub fn close(&self) {
        if self.bus.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(stream) = self.bus.stream.get() {
            stream.close();
        }
    }
}

impl fmt::Debug for Events {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Events")
            .field("topic", &self.bus.topic)
            .field("closed", &self.is_closed())
            .finish()
    }
}

/// A live subscription to one topic. Dropping it, or calling `close`,
/// unregisters it. The low-level stream parses no callbacks and owns no
/// registry.
pub struct EventStream {
    subscription: Subscription,
    topic: String,
}

impl EventStream {
    /// The topic this stream subscribes to.
    pub fn topic(&self) -> &str {
        &self.topic
    }

    /// The next envelope. A malformed row is returned as an error after being
    /// consumed, so a caller that reports and continues makes progress.
    pub async fn next(&self) -> Result<EventRecord> {
        let message = self.subscription.next().await?;
        parse_envelope(&message.payload, &self.topic)
    }

    /// Unregister now. Idempotent; a later `next` reports the closed stream.
    pub fn close(&self) {
        self.subscription.close();
    }
}

/// The automatic mutations a manager may append. Construction is gated on the
/// process having opened the topic's bus, so `None` means "write no row", not
/// "no listener": 2.5 wrote a row for a bus that existed even with no callback
/// attached, and the oracle records that distinction.
#[derive(Clone)]
pub(crate) struct Topic {
    channel: String,
    active: bool,
}

impl Topic {
    pub(crate) fn active(&self) -> bool {
        self.active
    }

    /// Build one automatic event only when the bus is active. The closure is
    /// not called on the cold path, so a manager does not serialize a payload
    /// (or parse a large raw value) for a bus nobody opened.
    pub(crate) fn event<F>(&self, event: &str, payload: F) -> Option<AutoEvent>
    where
        F: FnOnce() -> Option<Value>,
    {
        if !self.active {
            return None;
        }
        Some(AutoEvent {
            channel: self.channel.clone(),
            event: event.to_owned(),
            payload: payload()?,
        })
    }
}

/// One envelope an automatic mutation appends in the mutation's SQL
/// transaction.
pub(crate) struct AutoEvent {
    channel: String,
    event: String,
    payload: Value,
}

impl AutoEvent {
    /// Append inside the caller's transaction. This writes one channel row; it
    /// never calls a callback and never uses `Channel::publish`, so an automatic
    /// event cannot trigger another automatic `publish` event (the 2.5 storm a
    /// user could build by subscribing to the bus channel's own events).
    pub(crate) fn write(&self, c: &Connection) -> Result<()> {
        let raw = envelope(&self.event, &self.payload)?;
        crate::channel::append_now(c, &self.channel, &raw)?;
        Ok(())
    }
}

/// The automatic-event topic for one manager, with its activation bit read
/// once. `kind` is the 2.5 class prefix: `dict`, `list`, `queue`, `log`,
/// `blob`, `documents`, `vectors`, `graph`, `channel`.
pub(crate) fn topic(db: &Database, kind: &str, name: &str) -> Topic {
    let channel = channel_name(&format!("{kind}:{name}")).unwrap_or_default();
    let active = !channel.is_empty() && db.channels().is_active(&channel);
    Topic { channel, active }
}

/// Write one optional automatic event inside a transaction.
///
/// 2.5 wrapped its automatic emit in `try/except` (`beaver/manager.py`): a
/// failed notification never failed the mutation. The event still shares the
/// mutation's transaction, so a successful write keeps the released
/// commit/rollback visibility, but an event-only statement failure is rolled
/// back to its own savepoint and the mutation commits. A database-wide fault
/// (disk full, I/O, corruption, a rollback trigger) is not swallowed: the
/// savepoint rollback or the transaction commit reports it.
pub(crate) fn write(c: &Connection, event: Option<&AutoEvent>) -> Result<()> {
    let Some(event) = event else {
        // No active bus, or no faithful payload: no savepoint is opened.
        return Ok(());
    };
    // `rusqlite::Connection::savepoint` needs `&mut`, and every manager passes
    // the shared `&Connection` from its operation closure. The equivalent
    // released SQL works on `&Connection` and nests inside the operation's own
    // savepoint.
    c.execute_batch("SAVEPOINT beaver_auto_event")?;
    match event.write(c) {
        Ok(()) => {
            c.execute_batch("RELEASE beaver_auto_event")?;
            Ok(())
        }
        Err(error) if event_only(&error) => {
            c.execute_batch("ROLLBACK TO beaver_auto_event")?;
            c.execute_batch("RELEASE beaver_auto_event")?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// A statement-local fault of the event row, not the database. A trigger's
/// `RAISE(ABORT)` arrives as `ConstraintViolation`; an oversized envelope is
/// `TooBig`; a malformed value is `TypeMismatch`. Everything else is a
/// transaction-level failure and must reach the caller.
fn event_only(error: &Error) -> bool {
    use rusqlite::ErrorCode;

    matches!(
        error,
        Error::Sql(rusqlite::Error::SqliteFailure(code, _))
            if matches!(
                code.code,
                ErrorCode::ConstraintViolation | ErrorCode::TooBig | ErrorCode::TypeMismatch
            )
    )
}

/// The exact 2.5 envelope: `id` is a UUID4 hex string, `timestamp` is the wall
/// clock as a float, and the field order is the released model's.
fn envelope(event: &str, payload: &Value) -> Result<String> {
    let value = json!({
        "id": new_id()?,
        "event": event,
        "payload": payload,
        "timestamp": wallclock()?,
    });
    Ok(serde_json::to_string(&value)?)
}

/// The per-database, per-topic state. Only `Events` holds it strongly.
pub(crate) struct Bus {
    topic: String,
    channel: Channel,
    registry: Mutex<Registry>,
    stream: OnceCell<EventStream>,
    starting: AsyncMutex<()>,
    closed: AtomicBool,
    dispatching: AtomicBool,
    failures: AtomicU64,
    reporter: Mutex<Option<FailureHandler>>,
}

#[derive(Default)]
struct Registry {
    next_id: u64,
    callbacks: HashMap<String, Vec<Registration>>,
}

struct Registration {
    id: u64,
    callback: Callback,
}

impl Bus {
    fn new(channel: Channel, topic: &str) -> Self {
        Self {
            topic: topic.into(),
            channel,
            registry: Mutex::new(Registry::default()),
            stream: OnceCell::new(),
            starting: AsyncMutex::new(()),
            closed: AtomicBool::new(false),
            dispatching: AtomicBool::new(false),
            failures: AtomicU64::new(0),
            reporter: Mutex::new(None),
        }
    }

    fn check_open(&self) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::BusClosed);
        }
        Ok(())
    }

    fn register(&self, event: &str, callback: Callback) -> u64 {
        let mut registry = lock(&self.registry);
        registry.next_id = registry.next_id.wrapping_add(1);
        let id = registry.next_id;
        registry
            .callbacks
            .entry(event.into())
            .or_default()
            .push(Registration { id, callback });
        id
    }

    fn remove(&self, event: &str, id: u64) {
        let mut registry = lock(&self.registry);
        if let Some(entries) = registry.callbacks.get_mut(event) {
            entries.retain(|entry| entry.id != id);
            if entries.is_empty() {
                registry.callbacks.remove(event);
            }
        }
    }

    /// The subscription this bus owns, created on first use. The weak cache
    /// does not start one: a bus that only emits never registers a listener.
    async fn subscribe(&self) -> Result<&EventStream> {
        self.check_open()?;
        let _starting = self.starting.lock().await;
        self.check_open()?;
        self.stream
            .get_or_try_init(|| async {
                let subscription = self.channel.listen().await?;
                Ok::<_, Error>(EventStream {
                    subscription,
                    topic: self.topic.clone(),
                })
            })
            .await
    }

    /// The callbacks for one event, copied under the lock and released before
    /// the caller runs any of them.
    fn snapshot(&self, event: &str) -> Vec<Callback> {
        let registry = lock(&self.registry);
        registry
            .callbacks
            .get(event)
            .map(|entries| entries.iter().map(|entry| entry.callback.clone()).collect())
            .unwrap_or_default()
    }

    fn report(&self, event: Option<&str>, message: String) {
        self.failures.fetch_add(1, Ordering::Relaxed);
        let reporter = lock(&self.reporter).clone();
        if let Some(reporter) = reporter {
            let failure = EventFailure {
                topic: self.topic.clone(),
                event: event.map(str::to_owned),
                message,
            };
            // A panicking reporter must not take the bus down either.
            let _ = catch_unwind(AssertUnwindSafe(|| reporter(&failure)));
        }
    }
}

/// Polls `future` under `catch_unwind`, so a panic raised inside the future
/// becomes an `Err` for the driver instead of unwinding it.
///
/// This is the async counterpart of catching a synchronous callback: the
/// failure is one callback's, not the bus's. It only isolates a target that
/// unwinds. On `panic = "abort"` (the WASM probe) the panic aborts the host
/// before the driver can report, which is that target's panic policy.
struct CatchUnwind<F> {
    future: F,
}

impl<F> CatchUnwind<F> {
    fn new(future: F) -> Self {
        Self { future }
    }
}

impl<F: Future> Future for CatchUnwind<F> {
    type Output = std::result::Result<F::Output, Box<dyn std::any::Any + Send>>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `future` is structurally pinned behind `Pin<Self>`; it is
        // never moved out, and this wrapper is dropped after the outcome.
        let this = unsafe { self.get_unchecked_mut() };
        let future = unsafe { Pin::new_unchecked(&mut this.future) };
        match catch_unwind(AssertUnwindSafe(|| future.poll(context))) {
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

async fn run(bus: Weak<Bus>) -> Result<()> {
    let Some(current) = bus.upgrade() else {
        return Ok(());
    };
    if current.dispatching.swap(true, Ordering::AcqRel) {
        return Err(Error::Invalid("event bus is already dispatching".into()));
    }
    let _driver = Driver {
        bus: Arc::downgrade(&current),
    };
    drop(current);

    loop {
        let Some(current) = bus.upgrade() else {
            return Ok(());
        };
        if current.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        let stream = match current.subscribe().await {
            Ok(stream) => stream,
            Err(Error::BusClosed) => return Ok(()),
            Err(error) => {
                current.report(None, error.to_string());
                return Err(error);
            }
        };
        let record = match stream.next().await {
            Ok(record) => record,
            Err(Error::Invalid(message)) => {
                // A closed subscription and a malformed row share `Invalid`.
                // The bus's own flag tells them apart; a malformed row is
                // consumed, so reporting it and reading on makes progress.
                if current.closed.load(Ordering::Acquire) {
                    return Ok(());
                }
                current.report(None, message);
                continue;
            }
            Err(error) => {
                current.report(None, error.to_string());
                return Err(error);
            }
        };
        for callback in current.snapshot(&record.event) {
            match callback {
                Callback::Sync(callback) => {
                    match catch_unwind(AssertUnwindSafe(|| callback(&record))) {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => {
                            current.report(Some(&record.event), error.to_string());
                        }
                        Err(payload) => {
                            current.report(Some(&record.event), panic_message(payload));
                        }
                    }
                }
                Callback::Async(callback) => {
                    // Building the future runs the callback's own code; a panic
                    // there is the same per-callback failure as a sync panic.
                    let future = catch_unwind(AssertUnwindSafe(|| callback(record.clone())));
                    match future {
                        Ok(future) => match CatchUnwind::new(future).await {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => {
                                current.report(Some(&record.event), error.to_string());
                            }
                            Err(payload) => {
                                current.report(Some(&record.event), panic_message(payload));
                            }
                        },
                        Err(payload) => {
                            current.report(Some(&record.event), panic_message(payload));
                        }
                    }
                }
            }
        }
    }
}

/// Cancelling the driver task drops this guard, which releases the driver flag
/// and closes the bus: a cancelled driver must not leave a live subscription
/// queueing rows nobody reads.
struct Driver {
    bus: Weak<Bus>,
}

impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(bus) = self.bus.upgrade() {
            bus.dispatching.store(false, Ordering::Release);
            bus.closed.store(true, Ordering::Release);
            if let Some(stream) = bus.stream.get() {
                stream.close();
            }
        }
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        return (*message).to_owned();
    }
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    "callback panicked".into()
}

/// `__events_<topic>__`, with the released separator. A topic is a manager's
/// `<kind>:<name>` or a standalone bus name; it only has to be nonempty.
pub fn channel_name(topic: &str) -> Result<String> {
    if topic.is_empty() {
        return Err(Error::Invalid("event topic must be nonempty".into()));
    }
    let mut name = String::with_capacity(CHANNEL_PREFIX.len() + topic.len() + 2);
    name.push_str(CHANNEL_PREFIX);
    name.push_str(topic);
    name.push_str("__");
    Ok(name)
}

#[derive(Serialize)]
struct Envelope<'a, T: ?Sized> {
    id: String,
    event: &'a str,
    payload: &'a T,
    timestamp: f64,
}

fn parse_envelope(raw: &str, topic: &str) -> Result<EventRecord> {
    let value = crate::parse_json(raw)?;
    let object = value.as_object().ok_or_else(|| {
        Error::Invalid(format!("event envelope on `{topic}` is not a JSON object"))
    })?;
    let event = object
        .get("event")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Error::Invalid(format!("event envelope on `{topic}` has no string `event`"))
        })?
        .to_owned();
    let payload = object
        .get("payload")
        .cloned()
        .ok_or_else(|| Error::Invalid(format!("event envelope on `{topic}` has no `payload`")))?;
    // The released reader defaults both fields when they are absent and
    // rejects a present value of the wrong type; do the same instead of
    // inventing an `Option` the 2.5 model does not have.
    let id = match object.get("id") {
        None => new_id()?,
        Some(Value::String(id)) => id.clone(),
        Some(_) => {
            return Err(Error::Invalid(format!(
                "event envelope on `{topic}` has a non-string `id`"
            )));
        }
    };
    let timestamp = match object.get("timestamp") {
        None => wallclock()?,
        Some(value) => value.as_f64().ok_or_else(|| {
            Error::Invalid(format!(
                "event envelope on `{topic}` has a non-numeric `timestamp`"
            ))
        })?,
    };
    Ok(EventRecord {
        topic: topic.into(),
        event,
        id,
        timestamp,
        payload,
        raw: raw.into(),
    })
}

/// A version-4 UUID in the hex form 2.5's `uuid.uuid4().hex` writes.
fn new_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|_| Error::Randomness)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut id = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(id, "{byte:02x}");
    }
    Ok(id)
}

fn wallclock() -> Result<f64> {
    use web_time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| Error::Invalid(error.to_string()))
        .map(|elapsed| elapsed.as_secs_f64())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "events_coverage_tests.rs"]
mod coverage_tests;
