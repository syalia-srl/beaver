//! Line and branch coverage for the events module's guards and error paths.
//!
//! The happy paths live in `tests/events.rs`; these cases reach the topic
//! guard, envelope validation, a malformed row, transaction refusal and the
//! stream accessors that a normal caller never asks for.

use super::*;
use serde_json::{Value, json};

async fn open(name: &str) -> Database {
    let directory =
        std::env::temp_dir().join(format!("beaver-events-{name}-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&directory);
    Database::open(directory.to_string_lossy().into_owned())
        .await
        .unwrap()
}

fn envelope(event: &str, payload: serde_json::Value) -> String {
    json!({
        "id": "abc",
        "event": event,
        "payload": payload,
        "timestamp": 1.5,
    })
    .to_string()
}

#[test]
fn channel_name_uses_the_released_prefix_and_refuses_an_empty_topic() {
    assert_eq!(channel_name("desk").unwrap(), "__events_desk__");
    assert_eq!(channel_name("dict:notes").unwrap(), "__events_dict:notes__");
    assert_eq!(
        channel_name("").unwrap_err().to_string(),
        "event topic must be nonempty"
    );
}

#[tokio::test]
async fn emit_publishes_one_envelope_with_the_released_fields() {
    let db = open("emit").await;
    let events = db.events("desk").unwrap();
    assert_eq!(events.topic(), "desk");
    assert_eq!(events.channel().name(), "__events_desk__");

    events
        .emit(&envelope("closed", json!({"ticket": "T-1"})))
        .await
        .unwrap();
    let rows = db
        .channel("__events_desk__")
        .unwrap()
        .history(10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let stored: Value = crate::parse_json(&rows[0].payload).unwrap();
    assert_eq!(stored["event"], "closed");
    assert_eq!(stored["payload"], json!({"ticket": "T-1"}));
    assert_eq!(stored["id"], "abc");
}

#[tokio::test]
async fn emit_refuses_a_non_object_a_missing_event_and_a_missing_payload() {
    let db = open("refuse").await;
    let events = db.events("refuse").unwrap();

    for (raw, message) in [
        ("[1,2]", "is not a JSON object"),
        (r#"{"payload":1}"#, "has no string `event`"),
        (r#"{"event":1,"payload":1}"#, "has no string `event`"),
        (r#"{"event":"x"}"#, "has no `payload`"),
    ] {
        let error = events.emit(raw).await.unwrap_err().to_string();
        assert!(error.contains(message), "{error} lacks {message}");
    }
    assert_eq!(
        db.channel("__events_refuse__")
            .unwrap()
            .count()
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn a_subscription_receives_new_events_and_not_history() {
    let db = open("noreplay").await;
    let events = db.events("noreplay").unwrap();
    events.emit(&envelope("go", json!("before"))).await.unwrap();

    let stream = events.subscribe().await.unwrap();
    assert_eq!(stream.topic(), "noreplay");
    events.emit(&envelope("go", json!("after"))).await.unwrap();
    let record = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
        .await
        .expect("an event did not arrive")
        .unwrap();
    assert_eq!(record.event, "go");
    assert_eq!(record.payload, json!("after"));
    assert_eq!(record.id.as_deref(), Some("abc"));
    assert_eq!(record.timestamp, Some(1.5));
    assert_eq!(record.topic, "noreplay");
    assert!(record.raw.contains("\"after\""));
}

#[tokio::test]
async fn two_streams_each_get_every_event_in_order() {
    let db = open("fanout").await;
    let events = db.events("fanout").unwrap();
    let first = events.subscribe().await.unwrap();
    let second = events.subscribe().await.unwrap();
    for value in [1, 2, 3] {
        events.emit(&envelope("tick", json!(value))).await.unwrap();
    }
    for expected in [1, 2, 3] {
        let one = first.next().await.unwrap();
        let two = second.next().await.unwrap();
        assert_eq!(one.payload, json!(expected));
        assert_eq!(two.payload, json!(expected));
        assert_eq!(one.raw, two.raw);
    }
}

#[tokio::test]
async fn a_malformed_row_is_consumed_so_the_next_event_arrives() {
    let db = open("malformed").await;
    let events = db.events("malformed").unwrap();
    let stream = events.subscribe().await.unwrap();
    // A producer that bypasses `Events::emit` can still write a bad row.
    db.channel("__events_malformed__")
        .unwrap()
        .publish(&json!({"event": "broken"}))
        .await
        .unwrap();
    events.emit(&envelope("good", json!(1))).await.unwrap();

    let error = stream.next().await.unwrap_err().to_string();
    assert!(error.contains("has no `payload`"), "{error}");
    let record = stream.next().await.unwrap();
    assert_eq!(record.event, "good");
}

#[tokio::test]
async fn an_envelope_without_id_or_timestamp_is_still_readable() {
    let db = open("minimal").await;
    let events = db.events("minimal").unwrap();
    let stream = events.subscribe().await.unwrap();
    db.channel("__events_minimal__")
        .unwrap()
        .publish(&json!({"event": "bare", "payload": 7}))
        .await
        .unwrap();
    let record = stream.next().await.unwrap();
    assert_eq!(record.event, "bare");
    assert_eq!(record.id, None);
    assert_eq!(record.timestamp, None);
    assert_eq!(record.payload, json!(7));
}

#[tokio::test]
async fn session_emit_joins_the_transaction_and_rollback_removes_it() {
    let db = open("tx").await;
    let events = db.events("tx").unwrap();
    let stream = events.subscribe().await.unwrap();

    let session = db.session(Some(true)).await.unwrap();
    session
        .events("tx")
        .unwrap()
        .emit(&envelope("go", json!("rolled-back")))
        .await
        .unwrap();
    // Read through the session while it owns the connection.
    assert_eq!(
        session
            .channel("__events_tx__")
            .unwrap()
            .count()
            .await
            .unwrap(),
        1
    );
    session.finish(false).await.unwrap();
    assert_eq!(
        db.channel("__events_tx__").unwrap().count().await.unwrap(),
        0
    );

    let session = db.session(Some(true)).await.unwrap();
    session
        .events("tx")
        .unwrap()
        .emit(&envelope("go", json!("committed")))
        .await
        .unwrap();
    session.finish(true).await.unwrap();
    let record = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
        .await
        .expect("the committed event did not arrive")
        .unwrap();
    assert_eq!(record.payload, json!("committed"));
}

#[tokio::test]
async fn subscribe_inside_a_transaction_is_refused() {
    let db = open("refuse-tx").await;
    let session = db.session(Some(false)).await.unwrap();
    let error = session
        .events("tx")
        .unwrap()
        .subscribe()
        .await
        .err()
        .expect("subscribed inside a transaction")
        .to_string();
    assert!(error.contains("inside an open transaction"), "{error}");
    session.finish(false).await.unwrap();
}

#[tokio::test]
async fn closing_a_stream_unregisters_it_and_next_reports_closed() {
    let db = open("close").await;
    let events = db.events("close").unwrap();
    let stream = events.subscribe().await.unwrap();
    stream.close();
    stream.close();
    let error = stream.next().await.unwrap_err().to_string();
    assert!(error.contains("closed"), "{error}");
}

#[test]
fn an_event_id_is_a_uuid4_hex_string() {
    let id = event_id().unwrap();
    assert_eq!(id.len(), 32);
    assert!(
        id.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
    assert_eq!(&id[12..13], "4");
    assert!(matches!(&id[16..17], "8" | "9" | "a" | "b"));
}

#[test]
fn an_envelope_keeps_the_released_field_order_and_types() {
    let raw = super::envelope("set", &json!({"key": "a"})).unwrap();
    assert!(raw.starts_with("{\"id\":\""));
    assert!(raw.contains(",\"event\":\"set\",\"payload\":{\"key\":\"a\"},\"timestamp\":"));
    let parsed: Value = crate::parse_json(&raw).unwrap();
    assert_eq!(parsed["event"], "set");
    assert_eq!(parsed["payload"], json!({"key": "a"}));
    assert!(parsed["timestamp"].is_f64());
}

#[tokio::test]
async fn the_topic_gate_follows_the_bus_activation_boundary() {
    let db = open("topic-gate").await;
    let closed = topic(&db, "dict", "notes");
    assert!(!closed.active());
    assert!(closed.event("set", || Some(json!({}))).is_none());

    db.events("dict:notes").unwrap();
    let opened = topic(&db, "dict", "notes");
    assert!(opened.active());
    assert!(opened.event("set", || Some(json!({}))).is_some());

    // A malformed topic cannot happen for a validated manager name, but the
    // empty fallback stays closed instead of panicking.
    let empty = topic(&db, "", "");
    assert!(!empty.active());
    write(&*db.connection.lock().await, None).unwrap();
}
