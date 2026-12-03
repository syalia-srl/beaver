//! Channels in the released `__beaver_pubsub_log__` table.
//!
//! Every message is one row keyed by the publisher's wall-clock timestamp.
//! `publish`, `history`, `clear` and `count` are ordinary row operations, so
//! they join a transaction and a second process reads them after commit.
//!
//! # Delivery
//!
//! 2.5 kept one `PubSubEngine` per open database: an asyncio task that polled
//! the table every 100 ms, fanned each new row out to the queues registered at
//! that moment, and advanced a high-water timestamp. A subscription was one
//! `asyncio.Queue`, dropped in the generator's `finally`. Messages published
//! before a subscriber registered were not replayed; the engine had already
//! read them (measured on 2.5.0, see the issue).
//!
//! 3.0 keeps the same observable contract without a background task. Each
//! subscription records the instant it was created; `next` reads the rows
//! after the hub's high-water mark, dispatches them to every subscription that
//! was created at or before that row, and then pops its own copy. A message
//! published while nobody is waiting is therefore never lost for a subscriber
//! that registered first: the next poll of any subscriber fans it out to all of
//! them.
//!
//! The registration boundary is a wall-clock timestamp, so it is deterministic
//! only within one clock domain. Two observed backward-step outcomes are part
//! of the contract as it stands: a row committed after registration but
//! stamped behind the subscription's `since` is filtered and missed; a row
//! committed before registration but stamped ahead of `since` is replayed.
//! External writers are judged by their row timestamps in the same way, so
//! their clocks count too. The writer lock fixes the concurrent-commit race,
//! not clock skew. History, count and clear always see the committed rows.
//!
//! The queue is unbounded, as the 2.5 `asyncio.Queue` was: a slow consumer
//! accumulates memory and never blocks a publisher. There is no backpressure
//! in the released contract and none is added here.
//!
//! Delivery is local-only by decision (`C2` in the contract inventory). Two
//! database handles, or two processes, each own a hub; a listener in one reads
//! the rows another wrote after they commit, which is the cross-process part
//! 2.5 already had. Uncommitted rows are not delivered: 2.5's poller shared the
//! one connection and could hand a rolled-back message to a same-process
//! listener (measured); 3.0 reads through the normal connection lock, so a
//! committed-only view is the contract.

use crate::{Database, Error, Result, Session, events, operation::Owner};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use web_time::{SystemTime, UNIX_EPOCH};

use async_lock::Mutex as AsyncMutex;

/// How often an idle `next` looks for rows another process wrote. 2.5's
/// `PubSubEngine` slept the same 100 ms between polls.
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How many one-ULP nudges a publish tries when its wall-clock timestamp
/// collides with another row. The released primary key is the timestamp.
const COLLISION_RETRIES: usize = 3;

#[derive(Clone)]
pub struct Channel {
    owner: Owner,
    database: Database,
    name: String,
}

/// One delivered message. `payload` is the raw JSON text in the row, as the
/// released column stores it; the host parses it and a hand-edited row fails
/// there instead of wedging the dispatcher.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelMessage {
    pub channel: String,
    pub payload: String,
    pub timestamp: f64,
}

impl Database {
    pub fn channel(&self, name: &str) -> Result<Channel> {
        Channel::new(Owner::Database(self.clone()), self.clone(), name)
    }
}

impl Session {
    pub fn channel(&self, name: &str) -> Result<Channel> {
        Channel::new(Owner::Session(self.borrowed()), self.database(), name)
    }
}

const INSERT: &str = "INSERT INTO __beaver_pubsub_log__
                      (timestamp, channel_name, message_payload) VALUES (?,?,?)";
const HISTORY: &str = "SELECT timestamp, channel_name, message_payload
                       FROM __beaver_pubsub_log__
                       WHERE channel_name=? ORDER BY timestamp DESC LIMIT ?";
const COUNT: &str = "SELECT COUNT(*) FROM __beaver_pubsub_log__ WHERE channel_name=?";
const CLEAR: &str = "DELETE FROM __beaver_pubsub_log__ WHERE channel_name=?";
const NEW_ROWS: &str = "SELECT timestamp, channel_name, message_payload
                        FROM __beaver_pubsub_log__
                        WHERE timestamp > ? ORDER BY timestamp ASC";

impl Channel {
    fn new(owner: Owner, database: Database, name: &str) -> Result<Self> {
        if name.is_empty() {
            return Err(Error::Invalid("channel name must be nonempty".into()));
        }
        Ok(Self {
            owner,
            database,
            name: name.into(),
        })
    }

    /// The channel name this handle addresses.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Append one JSON value, serialized compactly. The Python binding uses
    /// `publish_raw` so the text the caller wrote is the text the row keeps,
    /// as 2.5's `json.dumps` was.
    pub async fn publish(&self, payload: &Value) -> Result<f64> {
        let raw = serde_json::to_string(payload)?;
        self.publish_raw(&raw).await
    }

    /// Append already-validated JSON text and return its timestamp.
    ///
    /// The timestamp is read inside the write operation, after the writer lock
    /// is held. Reading it before `BEGIN IMMEDIATE` let a third connection
    /// commit a later row first: a listener advanced its cursor past that row,
    /// then the first publisher committed an earlier timestamp and the cursor
    /// skipped it. The write lock also turns a timestamp collision into a
    /// single-writer retry; the released key stays a wall-clock float, so the
    /// lock does not order rows across a backward clock step.
    pub async fn publish_raw(&self, raw: &str) -> Result<f64> {
        let raw = raw.to_owned();
        let name = self.name.clone();
        let topic = events::topic(&self.database, "channel", &self.name);
        // The 2.5 payload was the Python value; raw text that is not JSON has
        // no faithful event payload and stores the row without one. The parse
        // only runs when the bus is active, so a cold publish of a large raw
        // payload is not deserialized for nobody.
        let notice = topic.event("publish", || {
            let payload = crate::parse_json(&raw).ok()?;
            Some(json!({"payload": payload}))
        });
        let stamp = self
            .owner
            .operate(true, move |c, _| {
                let timestamp = now()?;
                let stamp = insert(c, timestamp, &name, &raw)?;
                events::write(c, notice.as_ref())?;
                Ok(stamp)
            })
            .await?;
        self.database.channels().wake();
        Ok(stamp)
    }

    /// The newest `limit` messages, oldest first, as 2.5 returned them.
    /// A negative limit means no limit, which is how SQLite reads it.
    pub async fn history(&self, limit: i64) -> Result<Vec<ChannelMessage>> {
        let name = self.name.clone();
        self.owner
            .operate(false, move |c, _| history(c, &name, limit))
            .await
    }

    /// Delete this channel's rows. Other channels are untouched.
    pub async fn clear(&self) -> Result<()> {
        let name = self.name.clone();
        let topic = events::topic(&self.database, "channel", &self.name);
        let notice = topic.event("clear", || Some(json!({})));
        let active = notice.is_some();
        self.owner
            .operate(true, move |c, _| {
                c.execute(CLEAR, [name])?;
                events::write(c, notice.as_ref())?;
                Ok(())
            })
            .await?;
        if active {
            self.database.channels().wake();
        }
        Ok(())
    }

    /// The number of stored messages for this channel.
    pub async fn count(&self) -> Result<i64> {
        let name = self.name.clone();
        self.owner
            .operate(false, move |c, _| {
                Ok(c.prepare_cached(COUNT)?
                    .query_row([name], |row| row.get(0))?)
            })
            .await
    }

    /// Register a live subscription. Messages published after this call are
    /// delivered while the wall clock behaves; older history is not replayed.
    /// The boundary is a wall-clock timestamp, so a backward step can miss a
    /// row committed after registration but stamped behind this instant, and
    /// can replay a row committed before registration but stamped ahead of it.
    /// External writers are judged by their timestamps too; within one clock
    /// domain the post-registration boundary is deterministic.
    ///
    /// A channel handle created from a transaction refuses to listen while
    /// that transaction is open: the pump needs the connection, and a wait
    /// inside the writer would hold it forever. History, count, clear and
    /// publish work inside a transaction.
    pub async fn listen(&self) -> Result<Subscription> {
        if self.owner.in_transaction().await? {
            return Err(Error::Invalid(
                "cannot listen for channel messages inside an open transaction".into(),
            ));
        }
        self.subscribe_now()
    }

    pub(crate) fn subscribe_now(&self) -> Result<Subscription> {
        let since = now()?;
        let id = self.database.channels().register(&self.name, since);
        Ok(Subscription {
            hub: self.database.channels_arc(),
            database: self.database.clone(),
            id,
            since,
            channel: self.name.clone(),
            closed: AtomicBool::new(false),
        })
    }
}

fn insert(c: &Connection, timestamp: f64, name: &str, raw: &str) -> Result<f64> {
    let mut stamp = timestamp;
    let mut attempt = 0;
    loop {
        match c.prepare_cached(INSERT)?.execute(params![stamp, name, raw]) {
            Ok(_) => return Ok(stamp),
            Err(rusqlite::Error::SqliteFailure(code, _))
                if is_timestamp_collision(code.extended_code) && attempt < COLLISION_RETRIES =>
            {
                attempt += 1;
                stamp = f64::from_bits(stamp.to_bits().wrapping_add(1));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Only the timestamp primary key may be nudged. A trigger's `RAISE(ABORT)`,
/// a `CHECK` failure or a type error is an event-write fault, not a collision;
/// retrying it would hide the error behind 32 identical failures and, in the
/// automatic-event path, turn a real notification failure into a slow one.
fn is_timestamp_collision(extended_code: i32) -> bool {
    extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
        || extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
}

/// Append one row with the current wall clock. Automatic mutation events use
/// this directly inside their manager's write transaction, so a successful
/// event and the mutation commit or roll back together. The caller wraps the
/// write in an event-only savepoint; see [`crate::events::write`].
pub(crate) fn append_now(c: &Connection, name: &str, raw: &str) -> Result<f64> {
    insert(c, now()?, name, raw)
}

fn history(c: &Connection, name: &str, limit: i64) -> Result<Vec<ChannelMessage>> {
    let mut statement = c.prepare_cached(HISTORY)?;
    let rows = statement.query_map(params![name, limit], |row| {
        Ok((
            row.get::<_, f64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut messages = Vec::new();
    for row in rows {
        let (timestamp, channel, payload) = row?;
        messages.push(ChannelMessage {
            channel,
            payload,
            timestamp,
        });
    }
    // The query is newest-first so LIMIT keeps the newest N; callers get the
    // chronological order 2.5 returned.
    messages.reverse();
    Ok(messages)
}

fn now() -> Result<f64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| Error::Invalid(error.to_string()))
        .map(|elapsed| elapsed.as_secs_f64())
}

/// One live subscription. Dropping it, or calling `close`, unregisters it.
pub struct Subscription {
    hub: Arc<Hub>,
    database: Database,
    id: u64,
    since: f64,
    channel: String,
    closed: AtomicBool,
}

impl Subscription {
    pub fn channel(&self) -> &str {
        &self.channel
    }

    /// The instant this subscription registered. Rows stamped before it are
    /// not delivered to this subscription.
    pub fn since(&self) -> f64 {
        self.since
    }

    /// The next message, waiting up to one poll interval at a time.
    ///
    /// A dropped Rust `next` future leaves the subscription registered; only
    /// `close` or dropping the subscription unregisters it. The Python wrapper
    /// is different: its async generator runs `finally`, so cancelling the
    /// consumer unregisters the subscription, as 2.5's generator did.
    ///
    /// A lock timeout while reading is transient for a subscription: another
    /// task may hold this database's connection past `connection_timeout`, and
    /// 2.5's poller retried such a failure instead of ending the stream. The
    /// wait is retried; a schema or SQL failure is returned to the caller.
    pub async fn next(&self) -> Result<ChannelMessage> {
        loop {
            self.check_open()?;
            let observed = self.hub.generation();
            if let Some(buffered) = self.hub.pop(self.id) {
                self.check_open()?;
                return Ok(buffered.into_message());
            }
            match self.hub.pump(&self.database).await {
                Ok(()) => {}
                Err(error) if recoverable(&error) => {
                    self.hub.idle(observed).await;
                    continue;
                }
                Err(error) => return Err(error),
            }
            self.check_open()?;
            if let Some(buffered) = self.hub.pop(self.id) {
                self.check_open()?;
                return Ok(buffered.into_message());
            }
            self.hub.idle(observed).await;
        }
    }

    /// Unregister now. Idempotent; a later `next` reports the closed
    /// subscription instead of waiting. Waking the hub makes a consumer that
    /// is already asleep observe the close without waiting a whole poll.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.hub.unregister(self.id);
        self.hub.wake();
    }

    fn check_open(&self) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::Invalid("channel subscription is closed".into()));
        }
        Ok(())
    }
}

/// A failure that a live subscription retries instead of ending its stream.
/// `LockTimeout` is the configured connection wait expiring while another task
/// holds this handle. The pump only reads, so it never produces a write
/// snapshot conflict. A retry keeps already-buffered messages.
fn recoverable(error: &Error) -> bool {
    matches!(error, Error::LockTimeout)
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub.unregister(self.id);
    }
}

/// A raw row waiting in a subscription's queue. JSON is parsed when the
/// caller takes it, so one hand-edited row fails its own `next` instead of
/// wedging every channel's dispatcher.
struct Buffered {
    channel: String,
    raw: String,
    timestamp: f64,
}

impl Buffered {
    fn into_message(self) -> ChannelMessage {
        ChannelMessage {
            channel: self.channel,
            payload: self.raw,
            timestamp: self.timestamp,
        }
    }
}

struct SubscriptionState {
    id: u64,
    channel: String,
    since: f64,
    queue: VecDeque<Buffered>,
}

#[derive(Default)]
struct HubState {
    mark: f64,
    next_id: u64,
    subscriptions: Vec<SubscriptionState>,
    /// Event-bus channels whose bus has been opened in this process. This is
    /// the 2.5 activation boundary for automatic mutation events; it is
    /// process-local, exactly as the manager's `_event_manager` was.
    active: std::collections::HashSet<String>,
}

/// The dispatcher one open database owns. 2.5 had exactly one `PubSubEngine`
/// per `AsyncBeaverDB`; one `Database` here plays that role. Cloning a
/// `Database` shares the hub, and a second `Database::open` on the same file
/// gets its own.
pub(crate) struct Hub {
    pump: AsyncMutex<()>,
    state: Mutex<HubState>,
    /// Incremented by every same-process publish and close. A waiter records
    /// the value before it reads, so a wake that lands while the read is in
    /// flight cannot be lost between the final pop and the sleep.
    generation: AtomicU64,
    #[cfg(not(target_arch = "wasm32"))]
    notify: tokio::sync::Notify,
}

impl Hub {
    pub(crate) fn new() -> Self {
        Self {
            pump: AsyncMutex::new(()),
            state: Mutex::new(HubState::default()),
            generation: AtomicU64::new(0),
            #[cfg(not(target_arch = "wasm32"))]
            notify: tokio::sync::Notify::new(),
        }
    }

    fn register(&self, channel: &str, since: f64) -> u64 {
        let mut state = lock(&self.state);
        if state.subscriptions.is_empty() {
            // A live hub with no subscribers has no one that needs the rows
            // written while it was idle. Start the next subscriber at its own
            // registration instant instead of scanning that whole backlog and
            // dropping it row by row in the dispatch filter.
            state.mark = since;
        }
        let id = state.next_id;
        state.next_id += 1;
        state.subscriptions.push(SubscriptionState {
            id,
            channel: channel.into(),
            since,
            queue: VecDeque::new(),
        });
        id
    }

    fn unregister(&self, id: u64) {
        let mut state = lock(&self.state);
        state
            .subscriptions
            .retain(|subscription| subscription.id != id);
    }

    /// Open this event-bus channel for automatic mutation events in this
    /// process. Idempotent.
    pub(crate) fn activate(&self, channel: &str) {
        lock(&self.state).active.insert(channel.to_owned());
    }

    /// Whether automatic mutation events for this channel are enabled.
    pub(crate) fn is_active(&self, channel: &str) -> bool {
        lock(&self.state).active.contains(channel)
    }

    fn pop(&self, id: u64) -> Option<Buffered> {
        let mut state = lock(&self.state);
        let subscription = state
            .subscriptions
            .iter_mut()
            .find(|subscription| subscription.id == id)?;
        subscription.queue.pop_front()
    }

    /// How many subscriptions are registered. Used by the cancellation tests.
    #[cfg(test)]
    pub(crate) fn subscribers(&self) -> usize {
        lock(&self.state).subscriptions.len()
    }

    /// The high-water timestamp. Used by the first-subscriber tests.
    #[cfg(test)]
    pub(crate) fn mark(&self) -> f64 {
        lock(&self.state).mark
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub(crate) fn wake(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        #[cfg(not(target_arch = "wasm32"))]
        self.notify.notify_waiters();
    }

    /// Wait for a same-process publisher or the next poll tick, whichever
    /// comes first. The timer is the cross-process path: another process has
    /// no way to wake this hub.
    async fn idle(&self, observed: u64) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            // Register before checking the generation. `notify_waiters` wakes
            // only futures already waiting, so creating the future after a
            // publish that changed `observed` would lose that wake.
            let mut notified = std::pin::pin!(self.notify.notified());
            notified.as_mut().enable();
            if self.generation() != observed {
                return;
            }
            futures_lite::future::race(async { notified.await }, crate::delay(POLL_INTERVAL)).await;
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = observed;
            crate::delay(POLL_INTERVAL).await;
        }
    }

    /// Read rows after the mark once and fan them out to every subscription
    /// that predates each row. The gate serializes pollers so two `next` calls
    /// cannot dispatch the same row twice; the state lock is never held across
    /// the database read.
    async fn pump(&self, database: &Database) -> Result<()> {
        let _gate = self.pump.lock().await;
        let mark = lock(&self.state).mark;
        let owner = Owner::Database(database.clone());
        let rows = owner
            .operate(false, move |c, _| {
                let mut statement = c.prepare_cached(NEW_ROWS)?;
                let rows = statement.query_map([mark], |row| {
                    Ok((
                        row.get::<_, f64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?;
                let mut rows_out = Vec::new();
                for row in rows {
                    rows_out.push(row?);
                }
                Ok(rows_out)
            })
            .await?;
        if rows.is_empty() {
            return Ok(());
        }
        let mut state = lock(&self.state);
        // The mark never rewinds: a registration that reset it while this
        // read was in flight must not be undone by an older snapshot.
        state.mark = state.mark.max(rows[rows.len() - 1].0);
        for (timestamp, channel, raw) in rows {
            for subscription in &mut state.subscriptions {
                if subscription.channel != channel {
                    continue;
                }
                if timestamp < subscription.since {
                    continue;
                }
                subscription.queue.push_back(Buffered {
                    channel: channel.clone(),
                    raw: raw.clone(),
                    timestamp,
                });
            }
        }
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

impl Database {
    pub(crate) fn channels(&self) -> &Hub {
        &self.channels
    }

    pub(crate) fn channels_arc(&self) -> Arc<Hub> {
        self.channels.clone()
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "channel_coverage_tests.rs"]
mod coverage_tests;
