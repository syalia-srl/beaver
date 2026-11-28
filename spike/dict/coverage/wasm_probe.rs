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
