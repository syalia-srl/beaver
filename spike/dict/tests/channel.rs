use beaver_dict::{Database, Error};
use serde_json::json;
use std::time::Duration;
use tempfile::tempdir;

async fn open(path: &std::path::Path) -> Database {
    Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap()
}

async fn next(subscription: &beaver_dict::Subscription) -> serde_json::Value {
    let message = tokio::time::timeout(Duration::from_secs(5), subscription.next())
        .await
        .expect("a message did not arrive")
        .unwrap();
    serde_json::from_str(&message.payload).unwrap()
}

fn payloads(messages: Vec<beaver_dict::ChannelMessage>) -> Vec<serde_json::Value> {
    messages
        .into_iter()
        .map(|message| serde_json::from_str(&message.payload).unwrap())
        .collect()
}

#[tokio::test]
async fn publish_history_count_and_clear_keep_channel_rows_separate() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("basic.db")).await;
    let news = db.channel("news").unwrap();
    let other = db.channel("other").unwrap();

    news.publish(&json!("hello")).await.unwrap();
    news.publish(&json!("world")).await.unwrap();
    other.publish(&json!("noise")).await.unwrap();

    assert_eq!(news.count().await.unwrap(), 2);
    assert_eq!(other.count().await.unwrap(), 1);
    let history = news.history(100).await.unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].channel, "news");
    assert!(history[0].timestamp < history[1].timestamp);
    assert_eq!(payloads(history), vec![json!("hello"), json!("world")]);

    // The limit keeps the newest rows and still returns them oldest first;
    // a negative limit is SQLite's "no limit", as in 2.5.
    let newest = news.history(1).await.unwrap();
    assert_eq!(newest.len(), 1);
    assert_eq!(payloads(newest)[0], json!("world"));
    assert!(news.history(0).await.unwrap().is_empty());
    assert_eq!(news.history(-1).await.unwrap().len(), 2);

    news.clear().await.unwrap();
    assert_eq!(news.count().await.unwrap(), 0);
    assert_eq!(other.count().await.unwrap(), 1);
}

#[tokio::test]
async fn two_subscribers_each_get_every_message_in_order() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("fanout.db")).await;
    let channel = db.channel("broadcast").unwrap();
    let first = channel.listen().await.unwrap();
    let second = channel.listen().await.unwrap();

    for value in [1, 2, 3] {
        channel.publish(&json!(value)).await.unwrap();
    }

    // One pump fans every row out to both queues, so the order each consumer
    // sees is the published order regardless of who polls first.
    for expected in [1, 2, 3] {
        assert_eq!(next(&first).await, json!(expected));
        assert_eq!(next(&second).await, json!(expected));
    }
}

#[tokio::test]
async fn a_late_subscription_does_not_replay_history() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("late.db")).await;
    let channel = db.channel("c").unwrap();
    let early = channel.listen().await.unwrap();
    channel.publish(&json!("early")).await.unwrap();
    assert_eq!(next(&early).await, json!("early"));

    let late = channel.listen().await.unwrap();
    channel.publish(&json!("late")).await.unwrap();
    assert_eq!(next(&late).await, json!("late"));
}

#[tokio::test]
async fn an_unpolled_backlog_is_not_replayed_to_a_new_subscriber() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("empty.db")).await;
    let channel = db.channel("c").unwrap();

    // No subscriber exists, so no pump has read these rows: they are older
    // than any subscription and must not be replayed.
    channel.publish(&json!("before-1")).await.unwrap();
    channel.publish(&json!("before-2")).await.unwrap();
    let late = channel.listen().await.unwrap();
    channel.publish(&json!("after")).await.unwrap();
    assert_eq!(next(&late).await, json!("after"));
    assert_eq!(channel.count().await.unwrap(), 3);
}

#[tokio::test]
async fn subscriptions_are_ordered_by_channel_and_ignore_other_channels() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("order.db")).await;
    let a = db.channel("a").unwrap();
    let b = db.channel("b").unwrap();
    let sub_a = a.listen().await.unwrap();
    let sub_b = b.listen().await.unwrap();

    a.publish(&json!("a1")).await.unwrap();
    b.publish(&json!("b1")).await.unwrap();
    a.publish(&json!("a2")).await.unwrap();
    b.publish(&json!("b2")).await.unwrap();

    assert_eq!(next(&sub_a).await, json!("a1"));
    assert_eq!(next(&sub_a).await, json!("a2"));
    assert_eq!(next(&sub_b).await, json!("b1"));
    assert_eq!(next(&sub_b).await, json!("b2"));
}

#[tokio::test]
async fn dropping_a_wait_keeps_the_subscription_and_its_message() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("cancel.db")).await;
    let channel = db.channel("c").unwrap();
    let subscription = channel.listen().await.unwrap();

    // A cancelled wait is a dropped `next` future: the subscription stays
    // registered and a message published meanwhile is still delivered.
    let wait = subscription.next();
    drop(wait);
    channel.publish(&json!("survives")).await.unwrap();
    assert_eq!(next(&subscription).await, json!("survives"));
}

#[tokio::test]
async fn closing_a_subscription_unregisters_it() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("close.db")).await;
    let channel = db.channel("c").unwrap();
    let subscription = channel.listen().await.unwrap();
    subscription.close();
    let error = tokio::time::timeout(Duration::from_secs(5), subscription.next())
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(error, Error::Invalid(_)));
    // Closing twice is allowed.
    subscription.close();
}

#[tokio::test]
async fn a_transaction_publishes_and_rolls_back_without_delivery() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("tx.db")).await;
    let channel = db.channel("c").unwrap();
    let subscription = channel.listen().await.unwrap();

    let tx = db.transaction().await.unwrap();
    {
        let scoped = tx.channel("c").unwrap();
        scoped.publish(&json!("rolled")).await.unwrap();
        assert_eq!(scoped.count().await.unwrap(), 1);
        assert_eq!(scoped.history(10).await.unwrap().len(), 1);
    }
    tx.finish(false).await.unwrap();

    assert_eq!(channel.count().await.unwrap(), 0);
    // The rollback left nothing to deliver; the next message proves the
    // subscription still works.
    channel.publish(&json!("kept")).await.unwrap();
    assert_eq!(next(&subscription).await, json!("kept"));
}

#[tokio::test]
async fn a_transaction_commit_delivers_after_the_commit() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("commit.db")).await;
    let channel = db.channel("c").unwrap();
    let subscription = channel.listen().await.unwrap();

    let tx = db.transaction().await.unwrap();
    {
        let scoped = tx.channel("c").unwrap();
        scoped.publish(&json!("committed")).await.unwrap();
    }
    tx.finish(true).await.unwrap();

    assert_eq!(next(&subscription).await, json!("committed"));
}

#[tokio::test]
async fn listening_inside_an_open_transaction_is_refused() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("refuse.db")).await;
    let tx = db.transaction().await.unwrap();
    let error = tx.channel("c").unwrap().listen().await.err().unwrap();
    assert!(matches!(error, Error::Invalid(_)));
    tx.finish(false).await.unwrap();
}

#[tokio::test]
async fn two_database_handles_on_one_file_deliver_to_each_other() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("shared.db");
    let writer = open(&path).await;
    let reader = open(&path).await;
    let subscription = reader.channel("c").unwrap().listen().await.unwrap();

    writer
        .channel("c")
        .unwrap()
        .publish(&json!("cross-handle"))
        .await
        .unwrap();

    assert_eq!(next(&subscription).await, json!("cross-handle"));
    assert_eq!(
        reader
            .channel("c")
            .unwrap()
            .history(10)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn channel_names_are_nonempty_and_history_is_isolated() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("names.db")).await;
    assert!(matches!(db.channel(""), Err(Error::Invalid(_))));
    db.channel("a").unwrap().publish(&json!(1)).await.unwrap();
    assert_eq!(db.channel("b").unwrap().count().await.unwrap(), 0);
}

#[tokio::test]
async fn a_waiting_subscription_is_woken_by_a_later_publish() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("live.db")).await;
    let channel = db.channel("c").unwrap();
    let subscription = channel.listen().await.unwrap();

    // The consumer blocks first, so the first pump is empty and the idle wait
    // runs; the publish must wake it without waiting for the poll tick.
    let consumer: tokio::task::JoinHandle<serde_json::Value> = tokio::spawn(async move {
        serde_json::from_str(&subscription.next().await.unwrap().payload).unwrap()
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    channel.publish(&json!("wake")).await.unwrap();
    assert_eq!(consumer.await.unwrap(), json!("wake"));
}

fn reference(python: &std::path::Path, path: &std::path::Path, phase: &str) -> String {
    let output = std::process::Command::new(python)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/channel_exchange_25.py"
        ))
        .arg(phase)
        .arg(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "2.5 {} failed:\n{}\n{}",
        phase,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn reference_background(
    python: &std::path::Path,
    path: &std::path::Path,
    phase: &str,
    ready: &std::path::Path,
    go: &std::path::Path,
) -> std::process::Child {
    std::process::Command::new(python)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/channel_exchange_25.py"
        ))
        .arg(phase)
        .arg(path)
        .arg(ready)
        .arg(go)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

fn wait_for_file(path: &std::path::Path) {
    let start = std::time::Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the reference did not reach {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn unrelated(path: &std::path::Path) -> Vec<(String, Vec<Vec<String>>)> {
    use rusqlite::types::ValueRef;
    let connection = rusqlite::Connection::open(path).unwrap();
    connection.busy_timeout(Duration::from_secs(10)).unwrap();
    let mut tables = Vec::new();
    for table in ["__beaver_dicts__", "__beaver_lists__", "__beaver_logs__"] {
        let mut statement = connection
            .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
            .unwrap();
        let columns = statement.column_count();
        let rows = statement
            .query_map([], |row| {
                let mut fields = Vec::with_capacity(columns);
                for index in 0..columns {
                    fields.push(match row.get_ref(index)? {
                        ValueRef::Null => "null".into(),
                        ValueRef::Integer(value) => value.to_string(),
                        ValueRef::Real(value) => format!("{value:?}"),
                        ValueRef::Text(value) => format!("{:?}", String::from_utf8_lossy(value)),
                        ValueRef::Blob(value) => format!("{value:?}"),
                    });
                }
                Ok(fields)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        tables.push((table.to_owned(), rows));
    }
    tables
}

fn integrity(path: &std::path::Path) -> String {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap()
}

fn rust_schema(path: &std::path::Path) -> serde_json::Value {
    let connection = rusqlite::Connection::open(path).unwrap();
    let table: String = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='__beaver_pubsub_log__'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut statement = connection
        .prepare(
            "SELECT name, sql FROM sqlite_master WHERE type='index'
             AND tbl_name='__beaver_pubsub_log__' ORDER BY name",
        )
        .unwrap();
    let mut indexes = statement
        .query_map([], |row| {
            let name: String = row.get(0)?;
            let sql: Option<String> = row.get(1)?;
            Ok((name, sql))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    indexes.sort();
    let mut statement = connection
        .prepare("PRAGMA table_xinfo('__beaver_pubsub_log__')")
        .unwrap();
    let columns = statement
        .query_map([], |row| {
            Ok(serde_json::json!([
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ]))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    serde_json::json!({
        "table": table.split_whitespace().collect::<Vec<_>>().join(" "),
        "indexes": indexes
            .into_iter()
            .map(|(name, sql)| (name, sql.unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ")))
            .collect::<Vec<_>>(),
        "columns": columns,
    })
}

#[tokio::test]
#[ignore = "requires REFERENCE_PYTHON with beaver-db==2.5.0"]
async fn installed_25_channel_files_both_directions() {
    let python = std::env::var_os("REFERENCE_PYTHON").expect("set REFERENCE_PYTHON");
    let python = std::path::PathBuf::from(python);
    let directory = tempdir().unwrap();
    let path = directory.path().join("exchange.db");

    reference(&python, &path, "write");
    let before = unrelated(&path);
    assert_eq!(before.iter().map(|(_, rows)| rows.len()).sum::<usize>(), 4);

    {
        let db = open(&path).await;
        let channel = db.channel("shared").unwrap();
        assert_eq!(channel.count().await.unwrap(), 3);
        channel
            .publish(&json!({"from": "rust", "index": 3}))
            .await
            .unwrap();
        channel
            .publish(&json!({"from": "rust", "index": 4}))
            .await
            .unwrap();
        let payloads = payloads(channel.history(10).await.unwrap());
        assert_eq!(payloads.len(), 5);
        assert_eq!(payloads[0], json!({"from": "2.5", "index": 0}));
        assert_eq!(payloads[4], json!({"from": "rust", "index": 4}));
    }

    reference(&python, &path, "verify");
    {
        let db = open(&path).await;
        let payloads = payloads(db.channel("shared").unwrap().history(20).await.unwrap());
        assert_eq!(payloads.len(), 7);
        assert_eq!(payloads[5], json!({"from": "2.5", "index": 10}));
        assert_eq!(payloads[6], json!({"from": "2.5", "index": 11}));
    }
    assert_eq!(before, unrelated(&path));
    assert_eq!(integrity(&path), "ok");

    // The file 2.5 opened and the file Rust creates expose the same schema.
    let reference_schema: serde_json::Value =
        serde_json::from_str(reference(&python, &path, "schema").trim()).unwrap();
    let rust_path = directory.path().join("rust.db");
    {
        let db = open(&rust_path).await;
        db.channel("shared").unwrap();
    }
    assert_eq!(reference_schema, rust_schema(&rust_path));
}

#[tokio::test]
#[ignore = "requires REFERENCE_PYTHON with beaver-db==2.5.0"]
async fn installed_25_live_delivery_both_directions() {
    let python = std::env::var_os("REFERENCE_PYTHON").expect("set REFERENCE_PYTHON");
    let python = std::path::PathBuf::from(python);
    let directory = tempdir().unwrap();
    let path = directory.path().join("live.db");
    let ready = directory.path().join("ready");
    let go = directory.path().join("go");

    {
        let db = open(&path).await;
        let channel = db.channel("live").unwrap();
        let subscription = channel.listen().await.unwrap();
        std::fs::write(&ready, "ready").unwrap();
        let mut child = reference_background(&python, &path, "publish", &ready, &go);
        assert_eq!(next(&subscription).await, json!({"from": "2.5"}));
        let status = child.wait().unwrap();
        assert!(status.success());
    }
    std::fs::remove_file(&ready).unwrap();
    std::fs::remove_file(&go).unwrap();

    // The other direction: 2.5 listens, Rust publishes.
    let mut child = reference_background(&python, &path, "live", &ready, &go);
    wait_for_file(&ready);
    {
        let db = open(&path).await;
        db.channel("live")
            .unwrap()
            .publish(&json!({"from": "rust"}))
            .await
            .unwrap();
    }
    std::fs::write(&go, "go").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "2.5 live failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let printed: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap();
    assert_eq!(printed["received"], json!([{"from": "rust"}]));
}

#[tokio::test]
async fn reopening_a_file_without_list_storage_repairs_it() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("partial.db");
    {
        let db = open(&path).await;
        db.list("todo").push(json!("one")).await.unwrap();
    }
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch("DROP TABLE __beaver_lists__")
        .unwrap();
    drop(connection);
    let db = open(&path).await;
    assert_eq!(db.list("todo").count().await.unwrap(), 0);
    db.list("todo").push(json!("two")).await.unwrap();
}

#[tokio::test]
async fn a_later_pump_skips_rows_older_than_a_new_subscription() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("filter.db")).await;
    let channel = db.channel("c").unwrap();
    let sync = db.channel("sync").unwrap();
    let sync_subscription = sync.listen().await.unwrap();

    channel.publish(&json!("before")).await.unwrap();
    // This subscription registers after "before" but before the pump that
    // reads it, so the dispatch filter must drop "before" for it.
    let late = channel.listen().await.unwrap();
    sync.publish(&json!("sentinel")).await.unwrap();
    assert_eq!(next(&sync_subscription).await, json!("sentinel"));

    channel.publish(&json!("after")).await.unwrap();
    assert_eq!(next(&late).await, json!("after"));
}

#[tokio::test]
async fn reopening_a_file_without_channel_storage_repairs_it() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("no-channel.db");
    {
        let db = open(&path).await;
        db.channel("kept")
            .unwrap()
            .publish(&json!("one"))
            .await
            .unwrap();
    }
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "DROP INDEX idx_pubsub_channel_timestamp;
             DROP TABLE __beaver_pubsub_log__",
        )
        .unwrap();
    drop(connection);
    let db = open(&path).await;
    let channel = db.channel("kept").unwrap();
    assert_eq!(channel.count().await.unwrap(), 0);
    channel.publish(&json!("two")).await.unwrap();
    assert_eq!(channel.count().await.unwrap(), 1);
}

#[tokio::test]
async fn closing_discards_a_buffered_message() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("close-buffer.db")).await;
    let channel = db.channel("c").unwrap();
    let first = channel.listen().await.unwrap();
    let second = channel.listen().await.unwrap();
    channel.publish(&json!("buffered")).await.unwrap();
    // Drain the pump once so the row sits in both queues, then close one.
    assert_eq!(next(&first).await, json!("buffered"));
    second.close();
    assert!(matches!(second.next().await, Err(Error::Invalid(_))));
}
