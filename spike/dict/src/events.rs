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
//! * `subscribe` registers a live channel subscription. Events published
//!   before it are history, not delivery; the registration boundary is the
//!   channel's wall-clock instant and inherits the clock-rollback limits
//!   recorded for #83.
//! * A malformed envelope is an error for the row that carries it. It is
//!   consumed, so the next `next` makes progress; the caller reports it and
//!   continues (the wheel does that so one bad producer cannot silence a bus).
//!
//! The bus is local-only, unbounded and has no replay, exactly as the channel
//! slice decided (#81, C2). No schema is created or changed here.

use crate::{Channel, Database, Error, Result, Session, Subscription};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::fmt::Write as _;

/// The prefix 2.5 gives the channel that carries one topic's events.
pub const CHANNEL_PREFIX: &str = "__events_";

/// One event bus. Cloning it addresses the same topic and database.
#[derive(Clone)]
pub struct Events {
    channel: Channel,
    topic: String,
}

/// One delivered envelope. `raw` is the exact JSON text from the row, so the
/// host validates it with the released pydantic model; `event`, `payload`,
/// `id` and `timestamp` are the fields the core reads for tests and for the
/// stream's own validation.
#[derive(Debug, Clone, PartialEq)]
pub struct EventRecord {
    pub topic: String,
    pub event: String,
    pub id: Option<String>,
    pub timestamp: Option<f64>,
    pub payload: Value,
    pub raw: String,
}

/// A live subscription to one topic. Dropping it, or calling `close`,
/// unregisters it.
pub struct EventStream {
    subscription: Subscription,
    topic: String,
}

impl Database {
    /// The event bus for `topic`, publishing and listening on
    /// `__events_<topic>__`. A bus created from a transaction handle joins
    /// that transaction for `emit` and refuses to `subscribe` while it is
    /// open, as `Channel::listen` does.
    pub fn events(&self, topic: &str) -> Result<Events> {
        let channel = self.channel(&channel_name(topic)?)?;
        // 2.5 emitted a mutation's event only when the manager's bus had been
        // created in the writing process (`beaver/manager.py:216-225`). The
        // registered fact is what an automatic mutation checks, so a mutation
        // with no bus open pays one set lookup and writes no row.
        self.channels().activate(channel.name());
        Ok(Events {
            channel,
            topic: topic.into(),
        })
    }
}

impl Session {
    /// The event bus for `topic`, scoped to this transaction.
    pub fn events(&self, topic: &str) -> Result<Events> {
        let channel = self.channel(&channel_name(topic)?)?;
        self.database().channels().activate(channel.name());
        Ok(Events {
            channel,
            topic: topic.into(),
        })
    }
}

impl Events {
    /// The topic this bus addresses, without the channel prefix.
    pub fn topic(&self) -> &str {
        &self.topic
    }

    /// The channel that carries this bus's rows.
    pub fn channel(&self) -> &Channel {
        &self.channel
    }

    /// Append one envelope. The text is validated first so a caller cannot
    /// put a row on the bus that every listener would fail to parse; the
    /// stored text and the row timestamp are the channel's.
    pub async fn emit(&self, envelope: &str) -> Result<f64> {
        parse_envelope(envelope, &self.topic)?;
        self.channel.publish_raw(envelope).await
    }

    /// Register a live subscription. Events published after this call are
    /// delivered; older history is not replayed. Refused inside an open
    /// transaction on the same handle.
    pub async fn subscribe(&self) -> Result<EventStream> {
        let subscription = self.channel.listen().await?;
        Ok(EventStream {
            subscription,
            topic: self.topic.clone(),
        })
    }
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
        "id": event_id()?,
        "event": event,
        "payload": payload,
        "timestamp": crate::security::now(),
    });
    Ok(serde_json::to_string(&value)?)
}

fn event_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|_| Error::Randomness)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut id = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(id, "{byte:02x}");
    }
    Ok(id)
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
    let id = object.get("id").and_then(Value::as_str).map(str::to_owned);
    let timestamp = object.get("timestamp").and_then(Value::as_f64);
    Ok(EventRecord {
        topic: topic.into(),
        event,
        id,
        timestamp,
        payload,
        raw: raw.into(),
    })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "events_coverage_tests.rs"]
mod coverage_tests;
