#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn exercise_list() {
    use beaver_dict::Database;
    use serde_json::json;

    let database = Database::open(":memory:".into()).await.unwrap();
    let list = database.list("coverage");
    assert_eq!(list.count().await.unwrap(), 0);
    list.push(json!(1)).await.unwrap();
    list.prepend(json!(0)).await.unwrap();
    assert_eq!(list.get(0).await.unwrap(), json!(0));

    let transaction = database.transaction().await.unwrap();
    let scoped = transaction.list("coverage");
    scoped.push(json!(2)).await.unwrap();
    assert_eq!(scoped.count().await.unwrap(), 3);
    transaction.finish(false).await.unwrap();
    assert_eq!(list.count().await.unwrap(), 2);
    assert_eq!(list.pop().await.unwrap(), Some(json!(1)));

    let sealed = database
        .encrypted_dict("sealed", "fixture".into())
        .await
        .unwrap();
    sealed
        .set("message", json!({"count": 7}), None)
        .await
        .unwrap();
    drop(sealed);
    let reopened = database
        .encrypted_dict("sealed", "fixture".into())
        .await
        .unwrap();
    assert_eq!(reopened.get("message").await.unwrap(), json!({"count": 7}));
    assert!(matches!(
        database.dict("sealed").get("message").await,
        Err(beaver_dict::Error::CredentialsRequired)
    ));

    let held = database.transaction().await.unwrap();
    assert!(matches!(
        database
            .session_with_timeout(None, std::time::Duration::from_millis(20))
            .await,
        Err(beaver_dict::Error::LockTimeout)
    ));
    held.finish(false).await.unwrap();
    assert_eq!(list.count().await.unwrap(), 1);

    let vectors = database
        .vectors_with(
            "emb",
            beaver_dict::VectorOptions {
                dim: Some(2),
                exact_bytes: 8,
                ..Default::default()
            },
        )
        .unwrap();
    vectors.set("a", vec![1.0, 0.0]).await.unwrap();
    vectors.set("b", vec![0.0, 1.0]).await.unwrap();
    vectors.set("c", vec![0.7, 0.7]).await.unwrap();
    vectors.create_index().await.unwrap();
    let found = vectors
        .near(vec![1.0, 0.0], beaver_dict::Near::k(2))
        .await
        .unwrap();
    assert_eq!(found.hits.len(), 2);
    assert_eq!(found.hits[0].id, "a");
    assert!(!found.stats.exact);
    assert_eq!(vectors.stats().await.unwrap().indexed, 3);

    let sketch = database
        .sketch(
            "seen",
            beaver_dict::SketchOptions {
                capacity: 1_000,
                ..Default::default()
            },
        )
        .unwrap();
    sketch.add(b"a").await.unwrap();
    sketch
        .add_many(&[b"b".to_vec(), b"c".to_vec()])
        .await
        .unwrap();
    assert!(sketch.contains(b"a", false).await.unwrap());
    assert!(!sketch.contains(b"z", false).await.unwrap());
    assert!(sketch.count().await.unwrap() >= 3);
    assert_eq!(sketch.stats().await.unwrap().pending, 3);
    sketch.flush().await.unwrap();
    assert_eq!(sketch.stats().await.unwrap().pending, 0);
    sketch.clear().await.unwrap();
    assert_eq!(sketch.count().await.unwrap(), 0);

    let sqlite = rusqlite::Connection::open_in_memory().unwrap();
    sqlite
        .execute_batch("CREATE TABLE t (n); INSERT INTO t VALUES (1), (2)")
        .unwrap();
    let mut statement = sqlite.prepare("SELECT n FROM t").unwrap();
    let mut rows = statement.query([]).unwrap();
    assert_eq!(rows.next().unwrap().unwrap().get::<_, i32>(0).unwrap(), 1);
    let error = sqlite.execute_batch("DROP TABLE t").unwrap_err();
    assert_eq!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseLocked)
    );
    assert!(matches!(
        beaver_dict::Error::from(error),
        beaver_dict::Error::LockTimeout
    ));
    drop(rows);
    sqlite.execute_batch("DROP TABLE t").unwrap();
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn exercise_queue(path: Option<String>, mode: Option<String>) {
    use beaver_dict::{Database, Error, Format, LoadStrategy};
    use futures_lite::{StreamExt, future};
    use serde_json::json;
    use std::{io::Cursor, time::Duration};

    let database = Database::open(path.unwrap_or_else(|| ":memory:".into()))
        .await
        .unwrap();
    let queue = database.queue("probe").unwrap();
    if mode.as_deref() == Some("recover") {
        assert_eq!(queue.count().await.unwrap(), 1);
        assert_eq!(queue.get(false, None).await.unwrap().data, "committed");
        return;
    }
    assert!(queue.peek().await.unwrap().is_none());
    let small = Duration::from_millis(15);
    assert!(matches!(
        queue.get(true, Some(small)).await,
        Err(Error::QueueTimeout)
    ));
    assert!(matches!(
        queue.get(true, Some(Duration::ZERO)).await,
        Err(Error::QueueTimeout)
    ));
    assert!(matches!(
        queue.get(false, None).await,
        Err(Error::QueueEmpty)
    ));

    let cancelled = future::race(
        async { queue.get(true, None).await.map(|_| false) },
        async {
            futures_timer::Delay::new(small).await;
            Ok(true)
        },
    )
    .await
    .unwrap();
    assert!(cancelled);
    let (item, ()) = future::zip(queue.get(true, Some(Duration::from_secs(2))), async {
        futures_timer::Delay::new(small).await;
        queue.put(json!("awake"), -0.5).await.unwrap();
    })
    .await;
    assert_eq!(item.unwrap().data, "awake");

    let transaction = database.transaction().await.unwrap();
    let nested = transaction.nested().await.unwrap();
    let scoped = nested.queue("probe").unwrap();
    scoped.put_typed([1, 2], -0.25).await.unwrap();
    assert_eq!(
        scoped.peek_typed::<Vec<u8>>().await.unwrap().unwrap().data,
        [1, 2]
    );
    let mut snapshot = scoped.iter().await.unwrap();
    let dump = scoped.dump(Format::JsonLines, Vec::new()).await.unwrap();
    scoped.clear().await.unwrap();
    scoped
        .load(Format::JsonLines, LoadStrategy::Append, Cursor::new(dump))
        .await
        .unwrap();
    assert_eq!(snapshot.next().await.unwrap().data, json!([1, 2]));
    assert!(snapshot.next().await.is_none());
    nested.finish(false).await.unwrap();
    transaction.finish(false).await.unwrap();
    assert_eq!(queue.count().await.unwrap(), 0);

    if mode.as_deref() == Some("hold") {
        queue.put(json!("committed"), 0.0).await.unwrap();
        let tx = database.transaction().await.unwrap();
        let scoped = tx.queue("probe").unwrap();
        scoped.get(false, None).await.unwrap();
        scoped.put(json!("uncommitted"), -1.0).await.unwrap();
        js_sys::Reflect::set(&js_sys::global(), &"queueWriteHeld".into(), &true.into()).unwrap();
        std::future::pending::<()>().await;
    }
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn exercise_log() {
    use beaver_dict::{Database, Filter, Format, LoadStrategy, LogRange, Operator, Order};
    use serde_json::json;
    use std::{io::Cursor, time::Duration};

    let database = Database::open(":memory:".into()).await.unwrap();
    let first = database
        .indexed_log("fractional", vec!["label".into()])
        .unwrap();
    let start = 1.25;
    first
        .append_at(json!({"label":"first"}), Some(start))
        .await
        .unwrap();
    assert_eq!(first.reindex(Some(vec!["label".into()])).await.unwrap(), 1);
    assert!(first.indexes().await.unwrap()[0].complete);
    first
        .append_at(json!({"label":"between"}), Some(start + 0.5e-6))
        .await
        .unwrap();
    first
        .append_at(json!({"label":"duplicate"}), Some(start))
        .await
        .unwrap();
    let rows = first.range(LogRange::new()).await.unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1].timestamp, start + 0.5e-6);
    assert_eq!(rows[2].timestamp, start + 1e-6);
    assert_eq!(rows[2].data, json!({"label":"duplicate"}));

    let log = database
        .indexed_log("audit", vec!["actor".into(), "duration".into()])
        .unwrap();
    log.append_at(json!({"actor":"reader","duration":900}), Some(1.0))
        .await
        .unwrap();
    log.append_at(json!({"actor":"writer","duration":2000}), Some(2.0))
        .await
        .unwrap();
    log.append_at(json!({"actor":"reader","duration":50}), Some(3.0))
        .await
        .unwrap();
    assert_eq!(log.count().await.unwrap(), 3);

    let filter = Filter {
        path: "actor".into(),
        operator: Operator::Eq,
        value: json!("reader"),
    };
    let scanned = log
        .range(LogRange::new().filter(filter.clone()))
        .await
        .unwrap();
    assert_eq!(scanned.len(), 2);
    assert_eq!(log.reindex(None).await.unwrap(), 3);
    assert!(
        log.indexes()
            .await
            .unwrap()
            .iter()
            .all(|index| index.complete)
    );
    let indexed = log
        .range(LogRange::new().filter(filter.clone()))
        .await
        .unwrap();
    assert_eq!(indexed.len(), 2);
    let plan = log.explain(&[filter.clone()]).await.unwrap();
    assert_eq!(plan.indexed, ["actor"]);
    assert_eq!(plan.estimated_rows, 3);

    // Rebuilding one field must keep the other field's exact answers.
    let duration = Filter {
        path: "duration".into(),
        operator: Operator::Ge,
        value: json!(900),
    };
    assert_eq!(
        log.range(LogRange::new().filter(duration.clone()))
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(log.reindex(Some(vec!["actor".into()])).await.unwrap(), 3);
    assert_eq!(
        log.range(LogRange::new().filter(duration.clone()))
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        log.explain(&[duration]).await.unwrap().indexed,
        ["duration"]
    );

    log.append_batch(vec![
        (None, json!({"actor":"batch","duration":1})),
        (None, json!({"actor":"batch","duration":2})),
    ])
    .await
    .unwrap();
    assert_eq!(log.count().await.unwrap(), 5);
    let newest = log
        .range(LogRange::new().order(Order::Desc).limit(2))
        .await
        .unwrap();
    assert_eq!(newest.len(), 2);

    let json_dump = log.dump(Format::Json, Vec::new()).await.unwrap();
    let jsonl_dump = log.dump(Format::JsonLines, Vec::new()).await.unwrap();
    let target = database.log("target").unwrap();
    target
        .load(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(json_dump),
        )
        .await
        .unwrap();
    assert_eq!(target.count().await.unwrap(), 5);
    let target2 = database.log("target2").unwrap();
    target2
        .load(
            Format::JsonLines,
            LoadStrategy::Append,
            Cursor::new(jsonl_dump),
        )
        .await
        .unwrap();
    assert_eq!(target2.count().await.unwrap(), 5);

    let mut cursor = log.live(Duration::from_millis(1));
    log.append_at(json!({"actor":"future","duration":5}), Some(4102444800.0))
        .await
        .unwrap();
    let item = cursor.next_raw().await.unwrap().unwrap();
    assert_eq!(item.data, "{\"actor\":\"future\",\"duration\":5}");
    cursor.cancel();
    assert!(cursor.next_raw().await.unwrap().is_none());

    let transaction = database.transaction().await.unwrap();
    transaction
        .log("target")
        .unwrap()
        .append_at(json!({"rolled": true}), Some(20.0))
        .await
        .unwrap();
    transaction.finish(false).await.unwrap();
    assert_eq!(target.count().await.unwrap(), 5);
}

/// The browser has no sealed file to open. Both read-only constructors must
/// refuse with a typed error instead of opening a writable connection.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn exercise_readonly() {
    use beaver_dict::{Database, Error};
    use std::time::Duration;

    assert!(matches!(
        Database::open_read_only(":memory:".into()).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        Database::open_read_only_with_timeout(":memory:".into(), Duration::from_secs(1)).await,
        Err(Error::Invalid(_))
    ));
}

/// Locks have no browser binding yet, but the shared core compiles into WASM.
/// One create, exclude and release cycle keeps the module measured here.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn exercise_lock() {
    use beaver_dict::Database;

    let database = Database::open(":memory:".into()).await.unwrap();
    let lock = database.lock("probe").unwrap();
    assert!(!lock.acquired());
    assert!(lock.acquire(false).await.unwrap());
    assert!(lock.acquired());
    let other = database.lock("probe").unwrap();
    assert!(!other.acquire(false).await.unwrap());
    lock.release().await.unwrap();
    assert!(!lock.acquired());
    assert!(other.acquire(false).await.unwrap());
    other.release().await.unwrap();
}

/// Channels have no browser binding yet, but the shared core compiles into
/// WASM. Publish, read, clear, a rolled-back transaction and one live wait
/// keep the module measured on this lane.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn exercise_channel() {
    use beaver_dict::Database;
    use futures_lite::future;
    use serde_json::json;
    use std::time::Duration;

    let database = Database::open(":memory:".into()).await.unwrap();
    let channel = database.channel("probe").unwrap();
    channel.publish(&json!({"n": 1})).await.unwrap();
    channel.publish(&json!({"n": 2})).await.unwrap();
    assert_eq!(channel.count().await.unwrap(), 2);
    let history = channel.history(10).await.unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].payload, "{\"n\":1}");

    // A rolled-back publish is not stored.
    let transaction = database.transaction().await.unwrap();
    transaction
        .channel("probe")
        .unwrap()
        .publish(&json!({"n": 3}))
        .await
        .unwrap();
    transaction.finish(false).await.unwrap();
    assert_eq!(channel.count().await.unwrap(), 2);

    // The first poll is empty and takes the timer path; the delayed publish
    // is picked up on the next poll.
    let subscription = channel.listen().await.unwrap();
    let (message, ()) = future::zip(subscription.next(), async {
        futures_timer::Delay::new(Duration::from_millis(50)).await;
        channel.publish(&json!({"n": 4})).await.unwrap();
    })
    .await;
    assert_eq!(message.unwrap().payload, "{\"n\":4}");
    subscription.close();
    channel.clear().await.unwrap();
    assert_eq!(channel.count().await.unwrap(), 0);
}
