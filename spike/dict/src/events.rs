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
//!   A rollback removes the row and nothing is delivered.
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
use serde_json::Value;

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
