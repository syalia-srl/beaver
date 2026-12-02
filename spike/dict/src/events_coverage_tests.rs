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
        .emit_raw(&envelope("closed", json!({"ticket": "T-1"})))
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
        (r#"{"id":7,"event":"x","payload":1}"#, "non-string `id`"),
        (
            r#"{"event":"x","payload":1,"timestamp":"now"}"#,
            "non-numeric `timestamp`",
        ),
        (
            r#"{"event":"x","payload":1,"timestamp":null}"#,
            "non-numeric `timestamp`",
        ),
    ] {
        let error = events.emit_raw(raw).await.unwrap_err().to_string();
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
    events
        .emit_raw(&envelope("go", json!("before")))
        .await
        .unwrap();

    let stream = events.subscribe().await.unwrap();
    assert_eq!(stream.topic(), "noreplay");
    events
        .emit_raw(&envelope("go", json!("after")))
        .await
        .unwrap();
    let record = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
        .await
        .expect("an event did not arrive")
        .unwrap();
    assert_eq!(record.event, "go");
    assert_eq!(record.payload, json!("after"));
    assert_eq!(record.id, "abc");
    assert_eq!(record.timestamp, 1.5);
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
        events
            .emit_raw(&envelope("tick", json!(value)))
            .await
            .unwrap();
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
    events.emit_raw(&envelope("good", json!(1))).await.unwrap();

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
    assert_eq!(record.id.len(), 32);
    assert!(record.id.chars().all(|c| c.is_ascii_hexdigit()));
    assert!(record.timestamp > 0.0);
    assert_eq!(record.payload, json!(7));
    assert_eq!(record.raw, r#"{"event":"bare","payload":7}"#);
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
        .emit_raw(&envelope("go", json!("rolled-back")))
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
        .emit_raw(&envelope("go", json!("committed")))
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
    // The same refusal removes the registration `attach_async` just made.
    let error = session
        .events("tx")
        .unwrap()
        .attach_async("go", |_| async { Ok::<(), Error>(()) })
        .await
        .err()
        .expect("attached inside a transaction")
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
    let id = new_id().unwrap();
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

#[tokio::test]
async fn a_transaction_fault_is_not_an_event_only_failure() {
    // Only a statement-local event failure is swallowed; a database-wide
    // error must reach the caller through the savepoint or the commit. Drop
    // the event table so the automatic insert fails with a non-event code.
    let db = open("event-wide").await;
    let event = AutoEvent {
        channel: "__events_dict:x__".into(),
        event: "set".into(),
        payload: json!({"key": "a"}),
    };
    let connection = db.connection.lock().await;
    connection
        .execute_batch("DROP TABLE __beaver_pubsub_log__")
        .unwrap();
    let error = write(&connection, Some(&event)).unwrap_err();
    assert!(!event_only(&error));
}

#[tokio::test]
async fn the_callback_lifecycle_and_its_accessors() {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    let db = open("lifecycle").await;
    let events = db.events("lifecycle").unwrap();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = seen.clone();
    let handler = events
        .attach("go", move |record| {
            sink.lock().unwrap().push(record.id.clone());
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(handler.event(), "go");
    assert!(!handler.is_closed());
    assert!(format!("{handler:?}").contains("EventHandler"));
    assert!(format!("{events:?}").contains("lifecycle"));
    assert!(!events.is_closed());

    let running = tokio::spawn(events.dispatch());
    let written = events.emit("go", &json!({"n": 1})).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while seen.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(*seen.lock().unwrap(), vec![written.id.clone()]);
    assert_eq!(events.failures(), 0);

    events.detach(&handler).await;
    assert!(handler.is_closed());
    handler.off();
    events.close();
    assert!(events.is_closed());
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_closed_bus_is_replaced_by_a_fresh_one_and_the_old_one_refuses() {
    let db = open("replace").await;
    let first = db.events("replace").unwrap();
    first.close();
    let second = db.events("replace").unwrap();
    assert!(!second.is_closed());
    assert!(matches!(first.emit("go", &1).await, Err(Error::BusClosed)));
    assert!(matches!(
        first.attach("go", |_| Ok(())).await,
        Err(Error::BusClosed)
    ));
    second.close();
}

#[tokio::test]
async fn a_panicking_reporter_and_non_string_panics_are_isolated() {
    use std::time::Duration;

    let db = open("failure-panic").await;
    let events = db.events("failure-panic").unwrap();
    events
        .attach("go", |_| Err(Error::Invalid("callback boom".into())))
        .await
        .unwrap();
    events
        .attach("go", |_| std::panic::panic_any(7))
        .await
        .unwrap();
    events.set_failure_handler(|_| panic!("reporter boom"));

    let running = tokio::spawn(events.dispatch());
    events.emit("go", &1).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while events.failures() < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(events.failures() >= 2);
    events.close();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_malformed_row_is_reported_and_the_bus_continues() {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    let db = open("badrow").await;
    let events = db.events("badrow").unwrap();
    let messages: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = messages.clone();
    events.set_failure_handler(move |failure| sink.lock().unwrap().push(failure.to_string()));
    let seen: Arc<Mutex<Vec<i64>>> = Arc::default();
    let received = seen.clone();
    events
        .attach("good", move |record| {
            received
                .lock()
                .unwrap()
                .push(record.payload.as_i64().unwrap());
            Ok(())
        })
        .await
        .unwrap();

    let running = tokio::spawn(events.dispatch());
    db.channel("__events_badrow__")
        .unwrap()
        .publish(&json!({"event": "broken"}))
        .await
        .unwrap();
    events.emit("good", &1).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while seen.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(*seen.lock().unwrap(), vec![1]);
    let messages = messages.lock().unwrap().clone();
    assert!(
        messages
            .iter()
            .any(|message| message.contains("has no `payload`")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.starts_with("event dispatch for \"badrow\" failed")),
        "{messages:?}"
    );

    events.close();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_session_bus_emits_and_refuses_after_close() {
    let db = open("session-bus").await;
    let session = db.session(Some(true)).await.unwrap();
    let bus = session.events("s").unwrap();
    assert_eq!(bus.topic(), "s");
    assert_eq!(bus.channel().name(), "__events_s__");
    assert_eq!(bus.emit("go", &1).await.unwrap().payload, json!(1));
    bus.close();
    assert!(matches!(bus.emit("go", &2).await, Err(Error::BusClosed)));
    session.finish(true).await.unwrap();
}

#[tokio::test]
async fn dispatching_a_transaction_bus_inside_one_is_refused() {
    let db = open("driver-tx").await;
    let session = db.session(Some(false)).await.unwrap();
    let bus = session.events("tx").unwrap();
    let error = bus.dispatch().await.unwrap_err();
    assert!(matches!(error, Error::Invalid(_)), "{error:?}");
    session.finish(false).await.unwrap();
}

#[tokio::test]
async fn dispatch_returns_when_the_last_handle_is_dropped() {
    let db = open("driver-drop").await;
    let events = db.events("driver-drop").unwrap();
    let running = tokio::spawn(events.dispatch());
    drop(events);
    tokio::time::timeout(std::time::Duration::from_secs(5), running)
        .await
        .expect("the driver did not stop")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_second_driver_is_refused_and_cancelling_one_closes_the_bus() {
    let db = open("driver-twice").await;
    let events = db.events("driver-twice").unwrap();
    events.attach("tick", |_| Ok(())).await.unwrap();
    let first = tokio::spawn(events.dispatch());
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), events.dispatch())
        .await
        .expect("the second driver hung")
        .unwrap_err();
    assert!(
        matches!(&error, Error::Invalid(message) if message.contains("already dispatching")),
        "{error:?}"
    );
    first.abort();
    let _ = first.await;
    assert!(events.is_closed());
    assert!(matches!(
        events.emit("tick", &1).await,
        Err(Error::BusClosed)
    ));
}

#[tokio::test]
async fn removing_an_unknown_registration_is_a_no_op() {
    let db = open("remove-absent").await;
    let events = db.events("remove-absent").unwrap();
    events.bus.remove("never-registered", 7);
    assert_eq!(events.failures(), 0);
    events.close();
}

#[tokio::test]
async fn dropping_a_driver_after_its_bus_is_gone_is_safe() {
    let db = open("driver-gone").await;
    let events = db.events("driver-gone").unwrap();
    let weak = Arc::downgrade(&events.bus);
    drop(events);
    drop(Driver { bus: weak });
}

#[tokio::test]
async fn a_callback_that_closes_the_bus_stops_the_loop_at_its_next_turn() {
    let db = open("top-close").await;
    let events = db.events("top-close").unwrap();
    let weak = Arc::downgrade(&events.bus);
    events
        .attach("go", move |_| {
            if let Some(bus) = weak.upgrade() {
                bus.closed.store(true, Ordering::Release);
                if let Some(stream) = bus.stream.get() {
                    stream.close();
                }
            }
            Ok(())
        })
        .await
        .unwrap();

    let running = tokio::spawn(events.dispatch());
    events.emit("go", &1).await.unwrap();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), running)
        .await
        .expect("the driver did not notice the closed bus")
        .unwrap();
    assert!(outcome.is_ok());
    assert!(events.is_closed());
}

#[tokio::test]
async fn closing_the_bus_while_the_driver_waits_to_subscribe_returns_ok() {
    let db = open("start-close").await;
    let events = db.events("start-close").unwrap();
    // Hold the subscription latch so the driver passes the loop's open check
    // and then blocks before its own open check can see the close.
    let latch = events.bus.starting.lock().await;
    let running = tokio::spawn(events.dispatch());
    while !events.bus.dispatching.load(Ordering::Acquire) {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    events.close();
    drop(latch);
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), running)
        .await
        .expect("the driver hung while waiting to subscribe")
        .unwrap();
    assert!(outcome.is_ok());
}

#[tokio::test]
async fn a_panicking_callback_with_a_string_payload_is_reported() {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    let db = open("string-panic").await;
    let events = db.events("string-panic").unwrap();
    let messages: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = messages.clone();
    events.set_failure_handler(move |failure| sink.lock().unwrap().push(failure.to_string()));
    events
        .attach("go", |_| {
            std::panic::panic_any(String::from("owned boom"));
        })
        .await
        .unwrap();

    let running = tokio::spawn(events.dispatch());
    events.emit("go", &1).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while messages.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        messages
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.contains("owned boom")),
        "{:?}",
        messages.lock().unwrap()
    );
    events.close();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_damaged_pubsub_table_is_reported_and_stops_the_driver() {
    use std::time::Duration;

    let directory =
        std::env::temp_dir().join(format!("beaver-events-damaged-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&directory);
    let path = directory.to_string_lossy().into_owned();
    let db = Database::open(path.clone()).await.unwrap();
    let events = db.events("damaged").unwrap();
    events.attach("go", |_| Ok(())).await.unwrap();
    let running = tokio::spawn(events.dispatch());
    while events.bus.stream.get().is_none() {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(150)).await;

    // A damaged side table must stop the bus loudly instead of spinning.
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .busy_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    connection
        .execute_batch("DROP TABLE __beaver_pubsub_log__")
        .unwrap();

    let outcome = tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .expect("the driver kept polling a damaged table")
        .unwrap();
    assert!(outcome.is_err());
    assert!(events.failures() >= 1);
}

#[tokio::test]
async fn payload_as_decodes_and_reports_a_mismatch() {
    #[derive(serde::Deserialize, Debug, PartialEq)]
    struct User {
        name: String,
    }

    let record = EventRecord {
        topic: "t".into(),
        event: "e".into(),
        id: "i".into(),
        timestamp: 1.0,
        payload: json!({"name": "Ana"}),
        raw: String::new(),
    };
    assert_eq!(
        record.payload_as::<User>().unwrap(),
        User { name: "Ana".into() }
    );
    assert!(record.payload_as::<Vec<i64>>().is_err());
}
