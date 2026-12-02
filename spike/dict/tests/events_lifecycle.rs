//! The public callback lifecycle, used the way an external crate would.
//!
//! These tests import only `beaver_dict`'s public surface. A consumer that
//! wants the released `attach`/`detach`/`emit` shape must not rebuild a
//! registry, a dispatch loop, snapshotting, failure isolation or a handler
//! token: `Events::attach`, `Events::dispatch`, `Events::emit` and
//! `EventHandler::off` are the whole contract.

use beaver_dict::{Database, Error, EventHandler, EventRecord, Events};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tempfile::tempdir;

async fn open(path: &Path) -> Database {
    Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap()
}

async fn wait_until(condition: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(condition(), "the condition never became true");
}

fn rows(path: &Path) -> Vec<Value> {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection.busy_timeout(Duration::from_secs(10)).unwrap();
    let mut statement = connection
        .prepare("SELECT message_payload FROM __beaver_pubsub_log__ ORDER BY timestamp")
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|row| serde_json::from_str(&row.unwrap()).unwrap())
        .collect()
}

fn driver(events: &Events) -> tokio::task::JoinHandle<beaver_dict::Result<()>> {
    tokio::spawn(events.dispatch())
}

#[tokio::test]
async fn attach_is_ready_before_the_driver_and_preserves_a_later_emit() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("ready.db");
    let db = open(&path).await;
    let events = db.events("ready").unwrap();
    let seen: Arc<Mutex<Vec<EventRecord>>> = Arc::default();

    let sink = seen.clone();
    let handler = events
        .attach("go", move |record| {
            sink.lock().unwrap().push(record.clone());
            Ok(())
        })
        .await
        .unwrap();
    assert!(handler.event() == "go");

    // No driver yet: the subscription is already registered, so the row is
    // preserved and delivered when the driver starts.
    let record = events
        .emit("go", &json!({"from": "consumer"}))
        .await
        .unwrap();
    assert_eq!(record.event, "go");
    assert_eq!(record.payload, json!({"from": "consumer"}));
    assert_eq!(record.id.len(), 32, "{record:?}");
    assert!(
        record.id.chars().all(|c| c.is_ascii_hexdigit()),
        "{record:?}"
    );
    assert_eq!(record.id.as_bytes()[12], b'4', "not a version-4 id");
    assert!(record.timestamp > 0.0, "{record:?}");
    assert!(seen.lock().unwrap().is_empty());

    let running = driver(&events);
    wait_until(|| !seen.lock().unwrap().is_empty()).await;
    let delivered = seen.lock().unwrap().clone();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].id, record.id);
    assert_eq!(delivered[0].timestamp, record.timestamp);
    assert_eq!(delivered[0].topic, "ready");
    assert_eq!(delivered[0].payload, json!({"from": "consumer"}));
    assert_eq!(rows(&path)[0]["id"], record.id);

    events.close();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_callback_can_detach_itself_and_detach_another_without_skipping() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("detach.db")).await;
    let events = db.events("detach").unwrap();
    let first: Arc<Mutex<Vec<i64>>> = Arc::default();
    let second: Arc<Mutex<Vec<i64>>> = Arc::default();

    // Handler 2 is removed by callback 1 during the first event. The snapshot
    // must still call handler 2 for that event and skip it for the next.
    let second_handler: Arc<Mutex<Option<EventHandler>>> = Arc::default();
    let slot = second_handler.clone();
    let first_sink = first.clone();
    events
        .attach("tick", move |record| {
            first_sink
                .lock()
                .unwrap()
                .push(record.payload.as_i64().unwrap());
            if let Some(handler) = slot.lock().unwrap().take() {
                handler.off();
            }
            Ok(())
        })
        .await
        .unwrap();
    let second_sink = second.clone();
    let handler = events
        .attach("tick", move |record| {
            second_sink
                .lock()
                .unwrap()
                .push(record.payload.as_i64().unwrap());
            Ok(())
        })
        .await
        .unwrap();
    *second_handler.lock().unwrap() = Some(handler);

    let running = driver(&events);
    events.emit("tick", &1).await.unwrap();
    wait_until(|| first.lock().unwrap().len() == 1 && second.lock().unwrap().len() == 1).await;
    events.emit("tick", &2).await.unwrap();
    wait_until(|| first.lock().unwrap().len() == 2).await;
    assert_eq!(*first.lock().unwrap(), vec![1, 2]);
    assert_eq!(*second.lock().unwrap(), vec![1]);

    events.close();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn self_detach_inside_a_callback_is_idempotent_and_safe() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("self.db")).await;
    let events = db.events("self").unwrap();
    let seen = Arc::new(Mutex::new(Vec::<i64>::new()));
    let slot: Arc<Mutex<Option<EventHandler>>> = Arc::default();

    let sink = seen.clone();
    let own = slot.clone();
    let handler = events
        .attach("tick", move |record| {
            sink.lock().unwrap().push(record.payload.as_i64().unwrap());
            if let Some(handler) = own.lock().unwrap().take() {
                handler.off();
                handler.off();
                assert!(handler.is_closed());
            }
            Ok(())
        })
        .await
        .unwrap();
    *slot.lock().unwrap() = Some(handler);

    let running = driver(&events);
    events.emit("tick", &1).await.unwrap();
    wait_until(|| seen.lock().unwrap().len() == 1).await;
    events.emit("tick", &2).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(*seen.lock().unwrap(), vec![1]);

    events.close();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn callback_errors_and_panics_are_isolated_and_reported() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("failure.db")).await;
    let events = db.events("failure").unwrap();
    let good = Arc::new(Mutex::new(Vec::<i64>::new()));
    let reported = Arc::new(Mutex::new(Vec::<String>::new()));

    let sink = reported.clone();
    events.set_failure_handler(move |failure| {
        sink.lock().unwrap().push(failure.to_string());
    });
    events
        .attach("tick", |_| Err(Error::Invalid("callback boom".into())))
        .await
        .unwrap();
    events
        .attach("tick", |_| panic!("panic boom"))
        .await
        .unwrap();
    let good_sink = good.clone();
    events
        .attach("tick", move |record| {
            good_sink
                .lock()
                .unwrap()
                .push(record.payload.as_i64().unwrap());
            Ok(())
        })
        .await
        .unwrap();

    let running = driver(&events);
    events.emit("tick", &1).await.unwrap();
    wait_until(|| !good.lock().unwrap().is_empty()).await;
    wait_until(|| reported.lock().unwrap().len() >= 2).await;
    assert!(events.failures() >= 2);
    let messages = reported.lock().unwrap().clone();
    assert!(
        messages.iter().any(|m| m.contains("callback boom")),
        "{messages:?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("panic boom")),
        "{messages:?}"
    );

    // The bus is still alive: another event reaches the good callback.
    events.emit("tick", &2).await.unwrap();
    wait_until(|| good.lock().unwrap().len() == 2).await;
    assert_eq!(*good.lock().unwrap(), vec![1, 2]);

    events.close();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn an_async_callback_is_awaited_in_order_and_can_emit_and_detach_itself() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("async.db")).await;
    let events = db.events("async").unwrap();
    let order: Arc<Mutex<Vec<String>>> = Arc::default();
    let nested: Arc<Mutex<Vec<i64>>> = Arc::default();

    let before = order.clone();
    events
        .attach("go", move |_| {
            before.lock().unwrap().push("sync".into());
            Ok(())
        })
        .await
        .unwrap();

    // Registered before the driver starts: the subscription is live, so the
    // async callback gets the event once dispatch begins.
    let slot: Arc<Mutex<Option<EventHandler>>> = Arc::default();
    let inner = order.clone();
    let emitted = nested.clone();
    let bus = events.clone();
    let own = slot.clone();
    let handler = events
        .attach_async("go", move |record| {
            let inner = inner.clone();
            let emitted = emitted.clone();
            let bus = bus.clone();
            let own = own.clone();
            async move {
                let value = record.payload.as_i64().unwrap();
                inner.lock().unwrap().push(format!("async-start:{value}"));
                // Async work is awaited in place, so the next registration
                // sees this callback finish first.
                tokio::time::sleep(Duration::from_millis(20)).await;
                inner.lock().unwrap().push("async-end".into());
                emitted.lock().unwrap().push(value);
                bus.emit("nested", &value).await.unwrap();
                if let Some(handler) = own.lock().unwrap().take() {
                    handler.off();
                    assert!(handler.is_closed());
                }
                Ok(())
            }
        })
        .await
        .unwrap();
    *slot.lock().unwrap() = Some(handler);

    let after = order.clone();
    let received = nested.clone();
    events
        .attach_async("go", move |record| {
            let after = after.clone();
            let received = received.clone();
            async move {
                after.lock().unwrap().push("after".into());
                received
                    .lock()
                    .unwrap()
                    .push(record.payload.as_i64().unwrap());
                Ok(())
            }
        })
        .await
        .unwrap();

    let running = driver(&events);
    events.emit("go", &1).await.unwrap();
    wait_until(|| nested.lock().unwrap().len() >= 2).await;
    assert_eq!(
        *order.lock().unwrap(),
        vec![
            "sync".to_string(),
            "async-start:1".to_string(),
            "async-end".to_string(),
            "after".to_string()
        ]
    );
    assert_eq!(*nested.lock().unwrap(), vec![1, 1]);

    // The async callback detached itself during the first event; the sync
    // callback and the later registration follow, and the second event never
    // reaches the detached one.
    events.emit("go", &2).await.unwrap();
    wait_until(|| nested.lock().unwrap().len() >= 3).await;
    assert_eq!(
        *order.lock().unwrap(),
        vec![
            "sync".to_string(),
            "async-start:1".to_string(),
            "async-end".to_string(),
            "after".to_string(),
            "sync".to_string(),
            "after".to_string()
        ]
    );
    assert_eq!(*nested.lock().unwrap(), vec![1, 1, 2]);

    events.close();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_failing_async_callback_is_reported_and_the_next_one_still_runs() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("async-failure.db")).await;
    let events = db.events("async-failure").unwrap();
    let reported = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::new(Mutex::new(Vec::<i64>::new()));

    let sink = reported.clone();
    events.set_failure_handler(move |failure| {
        sink.lock().unwrap().push(failure.to_string());
    });
    events
        .attach_async("tick", |_| async {
            Err(Error::Invalid("async boom".into()))
        })
        .await
        .unwrap();
    // A callback that panics while *building* its future is isolated too.
    events
        .attach_async("tick", |_| -> std::future::Ready<beaver_dict::Result<()>> {
            panic!("construct boom")
        })
        .await
        .unwrap();
    let good = seen.clone();
    events
        .attach_async("tick", move |record| {
            let good = good.clone();
            async move {
                good.lock().unwrap().push(record.payload.as_i64().unwrap());
                Ok(())
            }
        })
        .await
        .unwrap();

    let running = driver(&events);
    events.emit("tick", &1).await.unwrap();
    wait_until(|| seen.lock().unwrap().len() == 1).await;
    wait_until(|| reported.lock().unwrap().len() >= 2).await;
    assert!(events.failures() >= 2);
    let messages = reported.lock().unwrap().clone();
    assert!(
        messages.iter().any(|m| m.contains("async boom")),
        "{messages:?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("construct boom")),
        "{messages:?}"
    );

    events.emit("tick", &2).await.unwrap();
    wait_until(|| seen.lock().unwrap().len() == 2).await;
    assert_eq!(*seen.lock().unwrap(), vec![1, 2]);

    events.close();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn cancelling_the_driver_drops_an_awaited_async_callback_and_closes_the_bus() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("async-cancel.db")).await;
    let events = db.events("async-cancel").unwrap();
    let started = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicBool::new(false));

    let entered = started.clone();
    let guard = dropped.clone();
    events
        .attach_async("go", move |_| {
            let entered = entered.clone();
            let guard = guard.clone();
            async move {
                struct Guard(Arc<AtomicBool>);
                impl Drop for Guard {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::SeqCst);
                    }
                }
                let _guard = Guard(guard);
                entered.store(true, Ordering::SeqCst);
                std::future::pending::<()>().await;
                Ok(())
            }
        })
        .await
        .unwrap();

    let running = driver(&events);
    events.emit("go", &1).await.unwrap();
    wait_until(|| started.load(Ordering::SeqCst)).await;
    running.abort();
    let _ = running.await;
    assert!(dropped.load(Ordering::SeqCst), "the callback future leaked");
    assert!(events.is_closed());
    assert!(matches!(events.emit("go", &2).await, Err(Error::BusClosed)));
}

#[tokio::test]
async fn close_refuses_emit_and_attach_and_writes_no_rows() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("closed.db");
    let db = open(&path).await;
    let events = db.events("closed").unwrap();
    let seen = Arc::new(Mutex::new(Vec::<i64>::new()));

    let sink = seen.clone();
    let handler = events
        .attach("tick", move |record| {
            sink.lock().unwrap().push(record.payload.as_i64().unwrap());
            Ok(())
        })
        .await
        .unwrap();
    let running = driver(&events);
    events.emit("tick", &1).await.unwrap();
    wait_until(|| seen.lock().unwrap().len() == 1).await;
    let before = events.channel().count().await.unwrap();

    events.close();
    events.close();
    assert!(events.is_closed());
    running.await.unwrap().unwrap();

    let error = events.emit("tick", &2).await.unwrap_err();
    assert!(matches!(error, Error::BusClosed), "{error:?}");
    let error = events.attach("tick", |_| Ok(())).await.unwrap_err();
    assert!(matches!(error, Error::BusClosed), "{error:?}");
    let error = events
        .attach_async("tick", |_| async { Ok::<(), Error>(()) })
        .await
        .unwrap_err();
    assert!(matches!(error, Error::BusClosed), "{error:?}");
    let error = events.emit_raw("{}").await.unwrap_err();
    assert!(matches!(error, Error::BusClosed), "{error:?}");
    assert_eq!(events.channel().count().await.unwrap(), before);
    assert_eq!(rows(&path).len() as i64, before);

    // `off` on a handler whose bus is closed is still a silent no-op.
    handler.off();
    handler.off();
    assert!(handler.is_closed());
}

#[tokio::test]
async fn typed_payloads_round_trip_and_the_record_carries_the_envelope_fields() {
    #[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
    struct Signup {
        name: String,
        role: String,
    }

    let directory = tempdir().unwrap();
    let path = directory.path().join("typed.db");
    let db = open(&path).await;
    let events = db.events("typed").unwrap();
    let seen: Arc<Mutex<Vec<EventRecord>>> = Arc::default();
    let sink = seen.clone();
    events
        .attach("signup", move |record| {
            sink.lock().unwrap().push(record.clone());
            Ok(())
        })
        .await
        .unwrap();
    let running = driver(&events);

    let payload = Signup {
        name: "Ana".into(),
        role: "admin".into(),
    };
    let written = events.emit("signup", &payload).await.unwrap();
    wait_until(|| !seen.lock().unwrap().is_empty()).await;
    let delivered = seen.lock().unwrap()[0].clone();
    assert_eq!(delivered.payload_as::<Signup>().unwrap(), payload);
    assert_eq!(delivered.id, written.id);
    assert_eq!(delivered.timestamp, written.timestamp);
    assert_eq!(
        rows(&path)[0]["payload"],
        json!({"name": "Ana", "role": "admin"})
    );

    // A payload that does not fit the caller's type fails that decode, not
    // the bus; the callback can report it and the next event still arrives.
    events
        .emit("signup", &json!({"name": "Bob"}))
        .await
        .unwrap();
    wait_until(|| seen.lock().unwrap().len() == 2).await;
    let second = seen.lock().unwrap()[1].clone();
    assert!(second.payload_as::<Signup>().is_err());

    events.close();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn raw_envelopes_keep_their_text_and_missing_fields_get_the_released_defaults() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("raw.db");
    let db = open(&path).await;
    let events = db.events("raw").unwrap();
    let stream = events.subscribe().await.unwrap();

    let raw = r#"{"event":"old","payload":{"n":1}}"#;
    let stamp = events.emit_raw(raw).await.unwrap();
    let record = stream.next().await.unwrap();
    assert_eq!(record.event, "old");
    assert_eq!(record.payload, json!({"n": 1}));
    assert_eq!(record.raw, raw);
    assert_eq!(record.id.len(), 32);
    assert!(record.timestamp > 0.0);
    assert!(stamp > 0.0);

    // A present but wrongly typed field is refused before a row is written,
    // as the released reader rejects it.
    for broken in [
        r#"{"id":7,"event":"x","payload":1}"#,
        r#"{"event":"x","payload":1,"timestamp":"now"}"#,
        r#"{"event":"x","payload":1,"timestamp":null}"#,
    ] {
        let error = events.emit_raw(broken).await.unwrap_err();
        assert!(matches!(error, Error::Invalid(_)), "{error:?}");
    }
    assert_eq!(events.channel().count().await.unwrap(), 1);

    events.close();
    stream.close();
}

#[tokio::test]
async fn events_are_committed_only() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("tx.db")).await;
    let events = db.events("tx").unwrap();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = seen.clone();
    events
        .attach("go", move |record| {
            sink.lock()
                .unwrap()
                .push(record.payload.as_str().unwrap().into());
            Ok(())
        })
        .await
        .unwrap();
    let running = driver(&events);

    let tx = db.transaction().await.unwrap();
    tx.events("tx")
        .unwrap()
        .emit("go", &"uncommitted")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(seen.lock().unwrap().is_empty());
    tx.finish(false).await.unwrap();
    assert_eq!(events.channel().count().await.unwrap(), 0);
    assert!(seen.lock().unwrap().is_empty());

    let tx = db.transaction().await.unwrap();
    tx.events("tx")
        .unwrap()
        .emit("go", &"committed")
        .await
        .unwrap();
    assert!(seen.lock().unwrap().is_empty());
    tx.finish(true).await.unwrap();
    wait_until(|| !seen.lock().unwrap().is_empty()).await;
    assert_eq!(*seen.lock().unwrap(), vec!["committed"]);

    // A bus that would have to start its listener inside the transaction is
    // refused loudly; the write path still works.
    let error = {
        let tx = db.transaction().await.unwrap();
        let fresh = tx.events("fresh").unwrap();
        let result = fresh.attach("go", |_| Ok(())).await.err().unwrap();
        tx.finish(false).await.unwrap();
        result
    };
    assert!(
        matches!(&error, Error::Invalid(message) if message.contains("inside an open transaction")),
        "{error:?}"
    );

    events.close();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn two_handles_for_one_topic_share_one_registry() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("shared.db")).await;
    let attached = db.events("shared").unwrap();
    let emitted = db.events("shared").unwrap();
    let seen = Arc::new(Mutex::new(Vec::<i64>::new()));

    let sink = seen.clone();
    attached
        .attach("tick", move |record| {
            sink.lock().unwrap().push(record.payload.as_i64().unwrap());
            Ok(())
        })
        .await
        .unwrap();
    let running = driver(&emitted);
    emitted.emit("tick", &7).await.unwrap();
    wait_until(|| !seen.lock().unwrap().is_empty()).await;
    assert_eq!(*seen.lock().unwrap(), vec![7]);
    assert_eq!(attached.failures(), 0);

    emitted.close();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn reentrant_emit_from_a_callback_does_not_hold_the_connection() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("reentrant.db")).await;
    let events = db.events("reentrant").unwrap();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));

    let inner = events.clone();
    let first_sink = seen.clone();
    events
        .attach("outer", move |_| {
            first_sink.lock().unwrap().push("outer".into());
            let inner = inner.clone();
            // A callback runs after `next` released the connection lock; a
            // write here would deadlock if the driver held it across user code.
            tokio::spawn(async move {
                inner.emit("inner", &json!({"again": true})).await.unwrap();
            });
            Ok(())
        })
        .await
        .unwrap();
    let second_sink = seen.clone();
    events
        .attach("inner", move |record| {
            second_sink
                .lock()
                .unwrap()
                .push(record.payload["again"].to_string());
            Ok(())
        })
        .await
        .unwrap();

    let running = driver(&events);
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        events.emit("outer", &json!({})).await.unwrap();
        wait_until(|| seen.lock().unwrap().len() == 2).await;
    })
    .await;
    result.expect("a reentrant emit deadlocked");
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["outer".to_string(), "true".to_string()]
    );

    events.close();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn no_replay_but_history_is_kept() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("replay.db")).await;
    let events = db.events("replay").unwrap();
    events.emit("tick", &1).await.unwrap();

    let seen = Arc::new(Mutex::new(Vec::<i64>::new()));
    let sink = seen.clone();
    events
        .attach("tick", move |record| {
            sink.lock().unwrap().push(record.payload.as_i64().unwrap());
            Ok(())
        })
        .await
        .unwrap();
    let running = driver(&events);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(events.channel().history(10).await.unwrap().len(), 1);

    events.emit("tick", &2).await.unwrap();
    wait_until(|| !seen.lock().unwrap().is_empty()).await;
    assert_eq!(*seen.lock().unwrap(), vec![2]);

    events.close();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_second_driver_is_refused_and_cancelling_one_closes_the_bus() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("drivers.db")).await;
    let events = db.events("drivers").unwrap();
    events.attach("tick", |_| Ok(())).await.unwrap();

    let first = driver(&events);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let error = tokio::time::timeout(Duration::from_secs(5), events.dispatch())
        .await
        .expect("the second driver hung")
        .unwrap_err();
    assert!(
        matches!(&error, Error::Invalid(message) if message.contains("already dispatching")),
        "{error:?}"
    );

    // Cancelling the driver releases the subscription and closes the bus
    // instead of leaving rows queueing for nobody.
    first.abort();
    let _ = first.await;
    assert!(events.is_closed());
    assert!(matches!(
        events.emit("tick", &1).await,
        Err(Error::BusClosed)
    ));
}

#[tokio::test]
async fn off_after_the_last_handle_dropped_is_a_no_op() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("off-gone.db")).await;
    let events = db.events("off-gone").unwrap();
    let handler = events.attach("go", |_| Ok(())).await.unwrap();

    // The handler holds only a weak reference, so it cannot resurrect a bus
    // whose last handle is gone; `off` still reports the handler closed.
    drop(events);
    handler.off();
    handler.off();
    assert!(handler.is_closed());
}

#[tokio::test]
async fn dropping_the_last_handle_while_a_callback_runs_stops_the_driver() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("drop-mid.db")).await;
    let events = db.events("drop-mid").unwrap();
    let entered = Arc::new(tokio::sync::Semaphore::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));

    let inside = entered.clone();
    let resume = release.clone();
    events
        .attach_async("go", move |_| {
            let inside = inside.clone();
            let resume = resume.clone();
            async move {
                inside.add_permits(1);
                let _permit = resume.acquire().await.unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();

    let running = driver(&events);
    events.emit("go", &1).await.unwrap();
    let permit = entered.acquire().await.unwrap();
    permit.forget();

    // The driver still holds the bus for this dispatch; dropping the last
    // handle must stop it on the next turn instead of waiting for a row.
    drop(events);
    release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .expect("the driver outlived its last handle")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn dropping_the_last_handle_stops_the_driver_and_releases_the_subscription() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("drop.db")).await;
    let events = db.events("drop").unwrap();
    let seen = Arc::new(Mutex::new(0));
    let sink = seen.clone();
    events
        .attach("tick", move |_| {
            *sink.lock().unwrap() += 1;
            Ok(())
        })
        .await
        .unwrap();
    let running = driver(&events);

    drop(events);
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .expect("the driver did not stop after the last handle dropped")
        .unwrap()
        .unwrap();

    // The next handle starts fresh: no callbacks and no backlog replay.
    let again = db.events("drop").unwrap();
    assert_eq!(again.failures(), 0);
    let stream = again.subscribe().await.unwrap();
    again.emit("tick", &1).await.unwrap();
    let record = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.payload, json!(1));
    stream.close();
}

#[tokio::test]
async fn a_panic_while_polling_an_async_callback_is_isolated_and_reported() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("async-panic.db")).await;
    let events = db.events("async-panic").unwrap();
    let reported = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::new(Mutex::new(Vec::<i64>::new()));
    let polls = Arc::new(AtomicU64::new(0));

    let sink = reported.clone();
    events.set_failure_handler(move |failure| {
        sink.lock().unwrap().push(failure.to_string());
    });
    let polled = polls.clone();
    events
        .attach_async("tick", move |_| {
            let polled = polled.clone();
            async move {
                polled.fetch_add(1, Ordering::SeqCst);
                // Yield once first: this panic happens inside the future's
                // poll, never while the callback builds it.
                tokio::task::yield_now().await;
                panic!("poll boom");
            }
        })
        .await
        .unwrap();
    let good = seen.clone();
    events
        .attach_async("tick", move |record| {
            let good = good.clone();
            async move {
                good.lock().unwrap().push(record.payload.as_i64().unwrap());
                Ok(())
            }
        })
        .await
        .unwrap();

    let running = driver(&events);
    events.emit("tick", &1).await.unwrap();
    wait_until(|| !seen.lock().unwrap().is_empty()).await;
    wait_until(|| !reported.lock().unwrap().is_empty()).await;
    assert!(!events.is_closed(), "a callback panic closed the bus");
    assert!(
        reported.lock().unwrap()[0].contains("poll boom"),
        "{:?}",
        reported.lock().unwrap()
    );

    // The next registration and a later message still run; the panicking
    // callback stays registered, as a released sync callback would.
    events.emit("tick", &2).await.unwrap();
    wait_until(|| seen.lock().unwrap().len() == 2).await;
    wait_until(|| polls.load(Ordering::SeqCst) == 2).await;
    assert_eq!(*seen.lock().unwrap(), vec![1, 2]);
    assert!(events.failures() >= 2);
    assert!(!events.is_closed(), "a callback panic closed the bus");

    events.close();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_panicking_failure_handler_does_not_stop_delivery() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("async-panic-reporter.db")).await;
    let events = db.events("async-panic-reporter").unwrap();
    let seen = Arc::new(Mutex::new(Vec::<i64>::new()));

    events.set_failure_handler(|_| panic!("reporter boom"));
    events
        .attach_async("tick", |_| async {
            std::future::ready(()).await;
            panic!("poll boom");
        })
        .await
        .unwrap();
    let good = seen.clone();
    events
        .attach_async("tick", move |record| {
            let good = good.clone();
            async move {
                good.lock().unwrap().push(record.payload.as_i64().unwrap());
                Ok(())
            }
        })
        .await
        .unwrap();

    let running = driver(&events);
    events.emit("tick", &1).await.unwrap();
    wait_until(|| !seen.lock().unwrap().is_empty()).await;
    events.emit("tick", &2).await.unwrap();
    wait_until(|| seen.lock().unwrap().len() == 2).await;
    assert_eq!(*seen.lock().unwrap(), vec![1, 2]);
    assert!(events.failures() >= 2);
    assert!(!events.is_closed());

    events.close();
    running.await.unwrap().unwrap();
}
