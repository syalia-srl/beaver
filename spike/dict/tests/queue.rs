use beaver_dict::{Database, Error, Format, LoadStrategy, Queue};
use futures_lite::StreamExt;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io::Cursor, path::Path, process::Command, time::Duration};
use tempfile::tempdir;

const SHORT: Duration = Duration::from_millis(30);
const LIMIT: Duration = Duration::from_secs(10);

async fn open(path: &Path) -> Database {
    Database::open_with_timeout(path.to_str().unwrap().into(), LIMIT)
        .await
        .unwrap()
}

async fn values(queue: &Queue) -> Vec<Value> {
    queue
        .iter()
        .await
        .unwrap()
        .map(|item| item.data)
        .collect()
        .await
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Model {
    a: u32,
}

#[tokio::test]
async fn a_failed_write_releases_the_connection_before_the_next_call() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("release.db");
    let db = Database::open_with_timeout(path.to_str().unwrap().into(), Duration::ZERO)
        .await
        .unwrap();
    let q = db.queue("jobs").unwrap();
    q.put_raw("NaN".into(), 0.0).await.unwrap();
    assert!(matches!(q.get(false, None).await, Err(Error::Json(_))));
    // With a zero deadline the writer must find an idle connection, not one
    // still held by a deferred rollback of the failed decode.
    q.put_raw("ok".into(), 0.0).await.unwrap();
    assert_eq!(q.count().await.unwrap(), 2);
}

#[tokio::test]
async fn snapshots_order_codec_and_exchange() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("queue.db");
    let db = open(&path).await;
    assert!(matches!(db.queue(""), Err(Error::Invalid(_))));
    let q = db.queue("☃").unwrap();
    assert!(q.peek().await.unwrap().is_none());
    assert!(matches!(q.get(false, None).await, Err(Error::QueueEmpty)));
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO __beaver_priority_queues__ VALUES
        ('☃', -0.5, 1, '1'), ('☃', -0.5, 1, '1'), ('☃', -0.5, 1, '2'),
        ('☃', 0.25, 1, '3'), ('other', -9, 1, '0')",
    )
    .unwrap();

    let snapshot = q.iter().await.unwrap();
    assert_eq!(
        q.get(false, Some(Duration::ZERO)).await.unwrap().data,
        json!(1)
    );
    q.put(json!(4), -5.0).await.unwrap();
    assert_eq!(
        snapshot.map(|item| item.data).collect::<Vec<_>>().await,
        [json!(1), json!(1), json!(2), json!(3)]
    );
    assert_eq!(q.peek().await.unwrap().unwrap().data, json!(4));

    let target = db.queue("destination").unwrap();
    for format in [Format::Json, Format::JsonLines] {
        let bytes = q.dump(format, Vec::new()).await.unwrap();
        if format == Format::Json {
            let document: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(document["metadata"]["name"], "☃");
            assert_eq!(document["metadata"]["count"], 4);
            assert_eq!(document["metadata"]["type"], "Queue");
            assert_eq!(document["items"][1]["timestamp"], 1.0);
        }
        target
            .load(format, LoadStrategy::Overwrite, Cursor::new(bytes.clone()))
            .await
            .unwrap();
        assert_eq!(values(&target).await, values(&q).await);
        assert!(
            target
                .snapshot_raw()
                .await
                .unwrap()
                .iter()
                .all(|item| item.timestamp > 1.0)
        );
        target
            .load(format, LoadStrategy::Append, Cursor::new(bytes))
            .await
            .unwrap();
        assert_eq!(target.count().await.unwrap(), 8);
    }
    target
        .load(Format::Json, LoadStrategy::Overwrite, Cursor::new(b"{}"))
        .await
        .unwrap();
    assert_eq!(target.count().await.unwrap(), 0);
    target
        .load(
            Format::JsonLines,
            LoadStrategy::Append,
            Cursor::new(b"\n   \n"),
        )
        .await
        .unwrap();

    target.put_raw("NaN".into(), f64::INFINITY).await.unwrap();
    assert!(matches!(target.get(false, None).await, Err(Error::Json(_))));
    assert!(matches!(
        target.get(true, Some(Duration::ZERO)).await,
        Err(Error::Json(_))
    ));
    assert!(target.dump(Format::Json, Vec::new()).await.is_err());
    let clock = db.queue("clock").unwrap();
    raw.execute(
        "INSERT INTO __beaver_priority_queues__
         (queue_name, priority, timestamp, data) VALUES ('clock', 1.0, ?, '1')",
        [f64::INFINITY],
    )
    .unwrap();
    assert!(matches!(
        clock.dump(Format::Json, Vec::new()).await,
        Err(Error::Invalid(_))
    ));
    let item = target.get_raw(true, Some(Duration::ZERO)).await.unwrap();
    assert_eq!(item.data, "NaN");
    assert_eq!(item.priority, f64::INFINITY);
    target.put_typed(Model { a: 7 }, 0.0).await.unwrap();
    assert_eq!(
        target.peek_typed::<Model>().await.unwrap().unwrap().data,
        Model { a: 7 }
    );
    let mut models = target.iter_typed::<Model>().await.unwrap();
    assert_eq!(models.next().await.unwrap().data, Model { a: 7 });
    assert!(models.next().await.is_none());
    assert!(matches!(
        target.get_typed::<String>(false, None).await,
        Err(Error::Json(_))
    ));
    assert_eq!(
        target.get_typed::<Model>(false, None).await.unwrap().data,
        Model { a: 7 }
    );
    assert_eq!(db.queue("other").unwrap().count().await.unwrap(), 1);
}

#[tokio::test]
async fn nonfinite_sqlite_fields_stay_on_the_native_raw_path() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("queue.db");
    let db = open(&path).await;
    let q = db.queue("fields").unwrap();
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO __beaver_priority_queues__ VALUES
        ('fields', -9e999, 1, '\"negative\"'), ('fields', 9e999, -9e999, '\"positive\"')",
    )
    .unwrap();
    // A failing decoder keeps the row even when its SQLite fields are nonfinite.
    assert!(matches!(
        q.get_with(false, None, |_: &str| Err::<(), Error>(Error::Invalid(
            "rejected".into()
        )))
        .await,
        Err(Error::Invalid(_))
    ));
    assert_eq!(q.count().await.unwrap(), 2);
    // The native raw path still delivers Infinity unchanged.
    let first = q.get_raw(false, None).await.unwrap();
    assert_eq!(
        (first.priority, first.data.as_str()),
        (f64::NEG_INFINITY, "\"negative\"")
    );
    let second = q.get_raw(false, None).await.unwrap();
    assert_eq!(
        (second.priority, second.timestamp),
        (f64::INFINITY, f64::NEG_INFINITY)
    );
    assert_eq!(q.count().await.unwrap(), 0);
}

#[tokio::test]
async fn atomic_scopes_and_sql_errors() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("queue.db");
    let db = open(&path).await;
    let q = db.queue("work").unwrap();
    q.put(json!("base"), 1.0).await.unwrap();
    assert!(
        q.load(
            Format::JsonLines,
            LoadStrategy::Overwrite,
            Cursor::new(b"{\"priority\":1,\"data\":0}\n{")
        )
        .await
        .is_err()
    );
    assert_eq!(values(&q).await, [json!("base")]);

    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER reject_insert BEFORE INSERT ON __beaver_priority_queues__
         WHEN new.data = '8' BEGIN SELECT RAISE(FAIL, 'injected'); END;
         CREATE TRIGGER ignore_delete BEFORE DELETE ON __beaver_priority_queues__
         WHEN old.data = '6' BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    let root = db.transaction().await.unwrap();
    let nested = root.nested().await.unwrap();
    let scoped = nested.queue("work").unwrap();
    scoped.put(json!(6), -1.0).await.unwrap();
    assert!(matches!(
        scoped.get(false, None).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(scoped.clear().await, Err(Error::Invalid(_))));
    let input = br#"{"items":[{"priority":2,"data":7},{"priority":2,"data":8}]}"#;
    assert!(matches!(
        scoped
            .load(Format::Json, LoadStrategy::Append, Cursor::new(input))
            .await,
        Err(Error::Sql(_))
    ));
    assert_eq!(values(&scoped).await, [json!(6), json!("base")]);
    nested.finish(false).await.unwrap();
    assert!(matches!(scoped.count().await, Err(Error::SessionClosed)));
    assert_eq!(root.queue("work").unwrap().count().await.unwrap(), 2);
    root.finish(false).await.unwrap();
    assert_eq!(values(&q).await, [json!("base")]);

    raw.execute_batch(
        "DROP TRIGGER ignore_delete;
        CREATE TRIGGER fail_delete BEFORE DELETE ON __beaver_priority_queues__
        WHEN old.data = '8' BEGIN SELECT RAISE(FAIL, 'injected'); END;",
    )
    .unwrap();
    assert!(matches!(
        q.load(Format::Json, LoadStrategy::Overwrite, Cursor::new(input))
            .await,
        Err(Error::Sql(_))
    ));
    assert_eq!(values(&q).await, [json!("base")]);
    raw.execute_batch("DROP TRIGGER reject_insert").unwrap();
    q.put(json!(8), 2.0).await.unwrap();
    assert!(q.clear().await.is_err());
    assert_eq!(values(&q).await, [json!("base"), json!(8)]);
    raw.execute_batch(
        "CREATE TRIGGER ignore_insert BEFORE INSERT ON __beaver_priority_queues__
         WHEN new.data = '9' BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    assert!(matches!(q.put(json!(9), 3.0).await, Err(Error::Invalid(_))));
    assert_eq!(values(&q).await, [json!("base"), json!(8)]);
    raw.execute_batch("DROP TRIGGER ignore_insert").unwrap();
}

#[tokio::test]
async fn waiting_and_deadline_under_writer_contention() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("queue.db");
    let db = open(&path).await;
    let q = db.queue("jobs").unwrap();
    assert!(matches!(
        q.get(true, Some(SHORT)).await,
        Err(Error::QueueTimeout)
    ));
    assert!(matches!(
        q.get(true, Some(Duration::ZERO)).await,
        Err(Error::QueueTimeout)
    ));
    let waiter = tokio::spawn({
        let q = q.clone();
        async move { q.get(true, None).await }
    });
    tokio::time::sleep(SHORT).await;
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());

    q.put(json!(1), 0.0).await.unwrap();
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(matches!(
        q.get(true, Some(SHORT)).await,
        Err(Error::QueueTimeout)
    ));
    assert!(matches!(
        q.get(true, Some(Duration::ZERO)).await,
        Err(Error::QueueTimeout)
    ));
    raw.execute_batch("ROLLBACK").unwrap();
    assert_eq!(q.get(false, None).await.unwrap().data, json!(1));

    let root = db.transaction().await.unwrap();
    let scoped = root.queue("jobs").unwrap();
    assert!(matches!(
        scoped.get(true, None).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        scoped.get(true, Some(Duration::ZERO)).await,
        Err(Error::QueueTimeout)
    ));
    assert!(matches!(
        scoped.get(true, Some(SHORT)).await,
        Err(Error::QueueTimeout)
    ));
    root.finish(false).await.unwrap();
    let (item, ()) = tokio::join!(q.get(true, Some(LIMIT)), async {
        tokio::time::sleep(SHORT).await;
        q.put(json!(2), 0.0).await.unwrap();
    });
    assert_eq!(item.unwrap().data, json!(2));
}

#[tokio::test]
#[ignore = "requires the independently installed beaver-db 2.5.0 reference"]
async fn installed_25_queue_files_both_directions() {
    let directory = tempdir().unwrap();
    let py = std::env::var_os("REFERENCE_PYTHON").unwrap();
    let witness = format!("{}/tests/queue_exchange_25.py", env!("CARGO_MANIFEST_DIR"));
    let run = |mode: &str, path: &Path| {
        assert!(
            Command::new(&py)
                .args([witness.as_str(), mode])
                .arg(path)
                .current_dir(directory.path())
                .status()
                .unwrap()
                .success()
        );
    };

    let released = directory.path().join("released.db");
    run("create", &released);
    let q = open(&released).await.queue("a").unwrap();
    assert_eq!(
        values(&q).await,
        [json!({"id": "released"}), json!("second")]
    );
    assert_eq!(q.get(false, None).await.unwrap().priority, -2.25);
    q.put_raw("{\"id\": \"rust\"}".into(), -1.5).await.unwrap();
    run("check_released", &released);
    for (format, extension) in [(Format::Json, "json"), (Format::JsonLines, "jsonl")] {
        let target = open(&released).await.queue(extension).unwrap();
        let input = std::fs::read(released.with_extension(extension)).unwrap();
        target
            .load(format, LoadStrategy::Overwrite, Cursor::new(input))
            .await
            .unwrap();
        assert_eq!(
            values(&target).await,
            [json!({"id": "released"}), json!("second")]
        );
    }

    let rust = directory.path().join("rust.db");
    let q = open(&rust).await.queue("a").unwrap();
    q.put_raw("{\"id\": \"rust\"}".into(), -1.5).await.unwrap();
    for (format, extension) in [(Format::Json, "json"), (Format::JsonLines, "jsonl")] {
        std::fs::write(
            rust.with_extension(extension),
            q.dump(format, Vec::new()).await.unwrap(),
        )
        .unwrap();
    }
    run("check_rust", &rust);
    assert_eq!(
        q.get(false, None).await.unwrap().data,
        json!({"id": "released"})
    );
    assert_eq!(
        q.peek_raw().await.unwrap().unwrap().data,
        "{\"id\": \"rust\"}"
    );
}

#[tokio::test]
async fn existing_database_repairs_missing_index_and_rejects_wrong_schema() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("queue.db");
    let q = open(&path).await.queue("work").unwrap();
    q.put(json!("kept"), 1.0).await.unwrap();
    drop(q);
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch("DROP INDEX idx_priority_queue_order")
        .unwrap();
    assert_eq!(
        open(&path)
            .await
            .queue("work")
            .unwrap()
            .count()
            .await
            .unwrap(),
        1
    );
    for sql in [
        "DROP INDEX idx_priority_queue_order;
         CREATE INDEX idx_priority_queue_order
         ON __beaver_priority_queues__(queue_name, priority DESC, timestamp)",
        "DROP TABLE __beaver_priority_queues__;
         CREATE VIEW __beaver_priority_queues__ AS SELECT 1",
        "DROP VIEW __beaver_priority_queues__;
         CREATE TABLE __beaver_priority_queues__(data TEXT)",
    ] {
        raw.execute_batch(sql).unwrap();
        assert!(matches!(
            Database::open(path.to_str().unwrap().into()).await,
            Err(Error::UnsupportedSchema(_))
        ));
    }
}
