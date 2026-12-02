//! Events over the shared channel hub, including the installed-2.5 exchange.
//!
//! The storage is the released `__beaver_pubsub_log__` table, so the exchange
//! test alternates the two distributions over one file and compares the
//! envelope text, the unrelated rows and the schema.

use beaver_dict::{Database, EventRecord};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tempfile::tempdir;

async fn open(path: &Path) -> Database {
    Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap()
}

fn envelope(event: &str, payload: Value) -> String {
    json!({
        "id": format!("id-{event}"),
        "event": event,
        "payload": payload,
        "timestamp": 1.0,
    })
    .to_string()
}

async fn next(stream: &beaver_dict::EventStream) -> EventRecord {
    tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("an event did not arrive")
        .unwrap()
}

async fn history(db: &Database, topic: &str) -> Vec<Value> {
    let channel = format!("__events_{topic}__");
    db.channel(&channel)
        .unwrap()
        .history(100)
        .await
        .unwrap()
        .into_iter()
        .map(|message| serde_json::from_str(&message.payload).unwrap())
        .collect()
}

/// Fault-inject one event channel from outside the library. The channel schema
/// refuses triggers at open time, so this runs after the database is live; the
/// trigger is the same public SQLite boundary a hostile or damaged writer can
/// present.
fn inject_event_failure(path: &Path, topic: &str, event: &str, action: &str) {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .execute_batch(&format!(
            "CREATE TRIGGER inject_event_failure
             BEFORE INSERT ON __beaver_pubsub_log__
             WHEN NEW.channel_name = '__events_{topic}__'
              AND instr(NEW.message_payload, '\"event\":\"{event}\"') > 0
             BEGIN SELECT RAISE({action}, 'injected event failure'); END;"
        ))
        .unwrap();
}

fn reference(python: &Path, path: &Path, action: &str) -> String {
    let output = Command::new(python)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/events_exchange_25.py"
        ))
        .arg(action)
        .arg(path)
        .output()
        .expect("run the 2.5 reference");
    assert!(
        output.status.success(),
        "2.5 {action} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn reference_background(
    python: &Path,
    path: &Path,
    action: &str,
    ready: &Path,
    go: &Path,
) -> std::process::Child {
    Command::new(python)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/events_exchange_25.py"
        ))
        .arg(action)
        .arg(path)
        .arg(ready)
        .arg(go)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the 2.5 reference")
}

fn wait_for_file(path: &Path) {
    let start = Instant::now();
    while !path.exists() {
        assert!(start.elapsed() < Duration::from_secs(60), "no ready file");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn raw(path: &Path) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection.busy_timeout(Duration::from_secs(10)).unwrap();
    connection
}

fn unrelated(path: &Path) -> (i64, i64, i64) {
    let connection = raw(path);
    let count = |table: &str| -> i64 {
        connection
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    (
        count("__beaver_dicts__"),
        count("__beaver_lists__"),
        count("__beaver_logs__"),
    )
}

fn integrity(path: &Path) -> String {
    raw(path)
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap()
}

fn schema(path: &Path) -> Value {
    let connection = raw(path);
    let table: String = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='__beaver_pubsub_log__'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let indexes: Vec<(String, String)> = connection
        .prepare(
            "SELECT name, COALESCE(sql, '') FROM sqlite_master
             WHERE type='index' AND tbl_name='__beaver_pubsub_log__' ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    let columns: Vec<Value> = connection
        .prepare("PRAGMA table_xinfo('__beaver_pubsub_log__')")
        .unwrap()
        .query_map([], |row| {
            Ok(json!([
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ]))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    json!({
        "table": table.split_whitespace().collect::<Vec<_>>().join(" "),
        "indexes": indexes
            .into_iter()
            .map(|(name, sql)| json!([name, sql.split_whitespace().collect::<Vec<_>>().join(" ")]))
            .collect::<Vec<_>>(),
        "columns": columns,
    })
}

#[tokio::test]
async fn two_handles_on_one_file_deliver_events() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("shared.db");
    let writer = open(&path).await;
    let reader = open(&path).await;
    let stream = reader.events("shared").unwrap().subscribe().await.unwrap();

    writer
        .events("shared")
        .unwrap()
        .emit_raw(&envelope("go", json!("cross-handle")))
        .await
        .unwrap();
    let record = next(&stream).await;
    assert_eq!(record.event, "go");
    assert_eq!(record.payload, json!("cross-handle"));
}

#[tokio::test]
async fn topics_do_not_cross_and_events_keep_their_order() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("topics.db")).await;
    let first = db.events("a").unwrap();
    let second = db.events("b").unwrap();
    let stream = first.subscribe().await.unwrap();
    let other = second.subscribe().await.unwrap();

    for index in 0..5 {
        first
            .emit_raw(&envelope("tick", json!(index)))
            .await
            .unwrap();
        second
            .emit_raw(&envelope("tick", json!(100 + index)))
            .await
            .unwrap();
    }
    for index in 0..5 {
        assert_eq!(next(&stream).await.payload, json!(index));
        assert_eq!(next(&other).await.payload, json!(100 + index));
    }
    assert_eq!(history(&db, "a").await.len(), 5);
    assert_eq!(history(&db, "b").await.len(), 5);
}

#[tokio::test]
async fn a_closed_stream_unregisters_and_a_new_one_starts_at_its_own_instant() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("close.db")).await;
    let events = db.events("close").unwrap();
    let first = events.subscribe().await.unwrap();
    first.close();
    events
        .emit_raw(&envelope("before", json!(1)))
        .await
        .unwrap();

    let second = events.subscribe().await.unwrap();
    events.emit_raw(&envelope("after", json!(2))).await.unwrap();
    let record = next(&second).await;
    assert_eq!(record.event, "after");
    // The first subscription was closed, so it did not consume the new row.
    assert_eq!(history(&db, "close").await.len(), 2);
}

#[tokio::test]
#[ignore = "requires REFERENCE_PYTHON with beaver-db==2.5.0"]
async fn installed_25_exchange_both_directions() {
    let python = std::env::var_os("REFERENCE_PYTHON").expect("set REFERENCE_PYTHON");
    let python = PathBuf::from(python);
    let directory = tempdir().unwrap();
    let path = directory.path().join("exchange.db");

    // 2.5 writes three envelopes and unrelated rows.
    let written: Value = serde_json::from_str(&reference(&python, &path, "write")).unwrap();
    assert_eq!(written["count"], 3);
    let before = unrelated(&path);

    let db = open(&path).await;
    let stored = history(&db, "shared").await;
    assert_eq!(stored.len(), 3);
    assert_eq!(stored[0]["payload"], json!({"from": "2.5", "index": 0}));
    assert_eq!(stored[2]["payload"], json!({"from": "2.5", "index": 2}));
    let events = db.events("shared").unwrap();
    for index in 0..2 {
        if index == 0 {
            // The ergonomic path builds the released id and envelope
            // timestamp; 2.5 must read them back as its own model does.
            events
                .emit("shared", &json!({"from": "rust", "index": 10 + index}))
                .await
                .unwrap();
        } else {
            events
                .emit_raw(&envelope(
                    "shared",
                    json!({"from": "rust", "index": 10 + index}),
                ))
                .await
                .unwrap();
        }
    }
    drop(db);

    // 2.5 reads the Rust envelopes and appends two more.
    let verified: Value = serde_json::from_str(&reference(&python, &path, "verify")).unwrap();
    assert_eq!(verified["count"], 7);
    assert_eq!(unrelated(&path), before);
    assert_eq!(integrity(&path), "ok");

    let reference_schema: Value =
        serde_json::from_str(&reference(&python, &path, "schema").trim()).unwrap();
    let rust_path = directory.path().join("rust.db");
    {
        let db = open(&rust_path).await;
        db.events("shared").unwrap();
    }
    assert_eq!(reference_schema, schema(&rust_path));
}

#[tokio::test]
#[ignore = "requires REFERENCE_PYTHON with beaver-db==2.5.0"]
async fn installed_25_live_delivery_both_directions() {
    let python = std::env::var_os("REFERENCE_PYTHON").expect("set REFERENCE_PYTHON");
    let python = PathBuf::from(python);
    let directory = tempdir().unwrap();
    let path = directory.path().join("live.db");
    let ready = directory.path().join("ready");
    let go = directory.path().join("go");

    // 2.5 listens, Rust emits.
    let child = reference_background(&python, &path, "live", &ready, &go);
    wait_for_file(&ready);
    {
        let db = open(&path).await;
        db.events("shared")
            .unwrap()
            .emit_raw(&envelope("shared", json!({"from": "rust"})))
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
    let printed: Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap();
    assert_eq!(printed["received"], json!([{"from": "rust"}]));

    let _ = std::fs::remove_file(&ready);
    let _ = std::fs::remove_file(&go);

    // Rust listens, 2.5 emits.
    {
        let db = open(&path).await;
        let stream = db.events("shared").unwrap().subscribe().await.unwrap();
        std::fs::write(&ready, "ready").unwrap();
        let mut child = reference_background(&python, &path, "publish", &ready, &go);
        let record = next(&stream).await;
        assert_eq!(record.payload, json!({"from": "2.5"}));
        assert!(child.wait().unwrap().success());
    }
}

#[tokio::test]
async fn automatic_events_follow_the_released_matrix() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto.db")).await;

    let dict = db.dict("d");
    assert!(history(&db, "dict:d").await.is_empty());
    // Opening the bus is 2.5's activation boundary: a mutation now writes a
    // row even with no callback attached.
    db.events("dict:d").unwrap();
    dict.set("a", json!(1), None).await.unwrap();
    dict.set("a", json!(1), None).await.unwrap();
    dict.delete("a").await.unwrap();
    let rows = history(&db, "dict:d").await;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["event"], "set");
    assert_eq!(rows[1]["event"], "set");
    assert_eq!(rows[2]["event"], "del");
    assert_eq!(rows[2]["payload"], json!({"key": "a"}));

    // A failed delete writes nothing, and a clear writes one row even empty.
    assert!(dict.delete("missing").await.is_err());
    assert_eq!(history(&db, "dict:d").await.len(), 3);
    dict.clear().await.unwrap();
    let rows = history(&db, "dict:d").await;
    assert_eq!(rows.last().unwrap()["event"], "clear");
}

#[tokio::test]
async fn automatic_load_events_follow_the_released_matrix() {
    use beaver_dict::{Format, LoadStrategy};
    use std::io::Cursor;

    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto-load.db")).await;

    // dict: overwrite publishes the decorated clear, then one set per entry.
    db.events("dict:d").unwrap();
    db.dict("d")
        .import(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(
                r#"{"metadata":{"type":"Dict","name":"d","count":2},
                    "items":[{"key":"a","value":1},{"key":"b","value":2}]}"#,
            ),
        )
        .await
        .unwrap();
    let rows = history(&db, "dict:d").await;
    assert_eq!(
        rows.iter()
            .map(|row| row["event"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["clear", "set", "set"]
    );
    assert_eq!(rows[1]["payload"], json!({"key": "a"}));
    assert_eq!(rows[2]["payload"], json!({"key": "b"}));

    // list: overwrite clear, then one push per entry.
    db.events("list:l").unwrap();
    db.list("l")
        .load(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(r#"{"items":["a","b"]}"#),
        )
        .await
        .unwrap();
    let rows = history(&db, "list:l").await;
    assert_eq!(
        rows.iter()
            .map(|row| row["event"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["clear", "push", "push"]
    );
    assert_eq!(rows[1]["payload"], json!({}));

    // queue: its 2.5 clear carries no event, so only the two puts.
    db.events("queue:q").unwrap();
    db.queue("q")
        .unwrap()
        .load(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(
                r#"{"items":[{"priority":1.0,"timestamp":10,"data":{"a":1}},
                              {"priority":2.0,"timestamp":11,"data":{"b":2}}]}"#,
            ),
        )
        .await
        .unwrap();
    let rows = history(&db, "queue:q").await;
    assert_eq!(
        rows.iter()
            .map(|row| row["event"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["put", "put"]
    );

    // log: clear, then one log per entry with the stored JSON payload.
    db.events("log:l").unwrap();
    db.log("l")
        .unwrap()
        .load(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(
                r#"{"items":[{"timestamp":10.0,"data":{"a":1}},
                              {"timestamp":11.0,"data":{"b":2}}]}"#,
            ),
        )
        .await
        .unwrap();
    let rows = history(&db, "log:l").await;
    assert_eq!(
        rows.iter()
            .map(|row| row["event"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["clear", "log", "log"]
    );
    assert_eq!(rows[1]["payload"], json!({"data": {"a": 1}}));
    assert_eq!(rows[2]["payload"], json!({"data": {"b": 2}}));

    // blob: clear, then one put per entry.
    db.events("blob:b").unwrap();
    db.blob("b")
        .unwrap()
        .load(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(
                r#"{"items":[{"key":"a","payload":"MQ=="},
                              {"key":"b","payload":"Mg=="}]}"#,
            ),
        )
        .await
        .unwrap();
    let rows = history(&db, "blob:b").await;
    assert_eq!(
        rows.iter()
            .map(|row| row["event"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["clear", "put", "put"]
    );
    assert_eq!(rows[1]["payload"], json!({"key": "a"}));

    // docs: clear carries no event, so only the per-item index rows.
    db.events("documents:d").unwrap();
    db.docs("d")
        .unwrap()
        .load(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(
                r#"{"items":[{"id":"a","body":{"text":"one"}},
                              {"id":"b","body":{"text":"two"}}]}"#,
            ),
        )
        .await
        .unwrap();
    let rows = history(&db, "documents:d").await;
    assert_eq!(
        rows.iter()
            .map(|row| row["event"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["index", "index"]
    );
    assert_eq!(rows[0]["payload"], json!({}));
}

#[tokio::test]
async fn a_load_without_a_bus_writes_no_event_and_a_rollback_publishes_none() {
    use beaver_dict::{Format, LoadStrategy};
    use std::io::Cursor;

    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto-load-cold.db")).await;

    // No bus: the data lands and no event row is written.
    db.dict("cold")
        .import(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(r#"{"items":[{"key":"a","value":1}]}"#),
        )
        .await
        .unwrap();
    assert!(history(&db, "dict:cold").await.is_empty());
    assert_eq!(db.dict("cold").count().await.unwrap(), 1);

    // A rollback removes the imported rows and their events.
    db.events("dict:rolled").unwrap();
    let transaction = db.transaction().await.unwrap();
    transaction
        .dict("rolled")
        .import(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(r#"{"items":[{"key":"a","value":1}]}"#),
        )
        .await
        .unwrap();
    transaction.finish(false).await.unwrap();
    assert!(history(&db, "dict:rolled").await.is_empty());
    assert_eq!(db.dict("rolled").count().await.unwrap(), 0);
}

#[tokio::test]
async fn automatic_load_events_join_the_mutation_transaction() {
    use beaver_dict::{Format, LoadStrategy};
    use std::io::Cursor;

    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto-load-tx.db")).await;
    db.events("dict:d").unwrap();

    let transaction = db.transaction().await.unwrap();
    transaction
        .dict("d")
        .import(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(r#"{"items":[{"key":"a","value":1}]}"#),
        )
        .await
        .unwrap();
    transaction.finish(true).await.unwrap();
    let rows = history(&db, "dict:d").await;
    assert_eq!(
        rows.iter()
            .map(|row| row["event"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["clear", "set"]
    );
}

#[tokio::test]
async fn automatic_load_events_follow_append_without_a_clear() {
    use beaver_dict::{Format, LoadStrategy};
    use std::io::Cursor;

    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto-load-append.db")).await;
    db.events("dict:d").unwrap();
    db.dict("d")
        .import(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(r#"{"items":[{"key":"a","value":1}]}"#),
        )
        .await
        .unwrap();
    db.dict("d")
        .import(
            Format::Json,
            LoadStrategy::Append,
            Cursor::new(r#"{"items":[{"key":"b","value":2}]}"#),
        )
        .await
        .unwrap();
    let rows = history(&db, "dict:d").await;
    assert_eq!(
        rows.iter()
            .map(|row| row["event"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["clear", "set", "set"]
    );
    assert_eq!(db.dict("d").count().await.unwrap(), 2);
}

#[tokio::test]
async fn a_malformed_load_publishes_nothing() {
    use beaver_dict::{Format, LoadStrategy};
    use std::io::Cursor;

    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto-load-bad.db")).await;
    db.events("dict:d").unwrap();
    db.dict("d")
        .import(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(r#"{"items":[{"key":"a","value":1},{"key":"b"}]}"#),
        )
        .await
        .unwrap_err();
    assert!(history(&db, "dict:d").await.is_empty());
    assert_eq!(db.dict("d").count().await.unwrap(), 0);
}

#[tokio::test]
async fn deleting_an_absent_vector_is_a_successful_eventful_no_op() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto-vector-missing.db")).await;
    db.events("vectors:v").unwrap();
    let vectors = db.vectors("v").unwrap();
    vectors.delete("missing").await.unwrap();
    let rows = history(&db, "vectors:v").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["event"], "delete");
    assert_eq!(rows[0]["payload"], json!({"id": "missing"}));
    assert_eq!(vectors.count().await.unwrap(), 0);
}

#[tokio::test]
async fn automatic_events_cover_the_list_duplicates_and_no_ops() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto-list.db")).await;
    db.events("list:l").unwrap();
    let list = db.list("l");

    list.push(json!("a")).await.unwrap();
    list.insert(0, json!("b")).await.unwrap();
    list.insert(5, json!("c")).await.unwrap();
    list.pop().await.unwrap();
    list.pop().await.unwrap();
    list.pop().await.unwrap();
    list.pop().await.unwrap();
    let rows = history(&db, "list:l").await;
    let names: Vec<_> = rows
        .iter()
        .map(|row| row["event"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "push", "prepend", "insert", "push", "insert", "pop", "pop", "pop", "pop"
        ]
    );
    assert_eq!(rows[2]["payload"], json!({"index": 0}));
    assert_eq!(rows[4]["payload"], json!({"index": 5}));
}

#[tokio::test]
async fn automatic_events_cover_blob_set_and_batch_silence() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto-blob.db")).await;
    db.events("blob:b").unwrap();
    let blob = db.blob("b").unwrap();
    blob.set_raw("k".into(), vec![1]).await.unwrap();
    let rows = history(&db, "blob:b").await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["event"], "put");
    assert_eq!(rows[1]["event"], "set");
    assert_eq!(rows[0]["payload"], json!({"key": "k"}));
    assert_eq!(rows[1]["payload"], json!({"key": "k"}));

    // The released blob batch scope used `executemany` and emitted nothing;
    // it must not inherit the load path's per-item events.
    db.events("blob:batch").unwrap();
    db.blob("batch")
        .unwrap()
        .write_batch_raw(vec![
            ("a".into(), vec![1], None),
            ("b".into(), vec![2], None),
        ])
        .await
        .unwrap();
    assert!(history(&db, "blob:batch").await.is_empty());

    // The released batch scope used raw SQL and emitted nothing.
    db.dict("d");
    db.events("dict:d").unwrap();
    db.dict("d")
        .set_batch(vec![("a".into(), json!(1), None)])
        .await
        .unwrap();
    assert!(history(&db, "dict:d").await.is_empty());
    db.list("l")
        .write_batch(vec![json!("a")], vec![])
        .await
        .unwrap();
    db.events("list:l").unwrap();
    db.list("l")
        .write_batch(vec![json!("b")], vec![])
        .await
        .unwrap();
    // The bus opened after the first batch; only the second writes nothing
    // either, because write_batch is the batch path.
    assert!(history(&db, "list:l").await.is_empty());
}

#[tokio::test]
async fn automatic_events_join_the_mutation_transaction() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto-tx.db")).await;
    db.events("dict:d").unwrap();

    let transaction = db.transaction().await.unwrap();
    transaction
        .dict("d")
        .set("a", json!(1), None)
        .await
        .unwrap();
    transaction.finish(false).await.unwrap();
    assert!(history(&db, "dict:d").await.is_empty());

    let transaction = db.transaction().await.unwrap();
    transaction
        .dict("d")
        .set("a", json!(1), None)
        .await
        .unwrap();
    transaction.finish(true).await.unwrap();
    let rows = history(&db, "dict:d").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["event"], "set");
}

#[tokio::test]
async fn an_event_only_failure_commits_the_mutation_without_the_event() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("auto-event-failure.db");
    let db = open(&path).await;
    db.events("dict:d").unwrap();
    inject_event_failure(&path, "dict:d", "set", "ABORT");

    // 2.5 wrapped the emit in try/except: the mutation stands, the
    // notification is best effort.
    db.dict("d").set("a", json!(1), None).await.unwrap();
    assert_eq!(db.dict("d").get("a").await.unwrap(), json!(1));
    assert!(history(&db, "dict:d").await.is_empty());
}

#[tokio::test]
async fn a_partial_multi_event_sequence_keeps_the_events_that_wrote() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("auto-partial.db");
    let db = open(&path).await;
    db.events("blob:b").unwrap();
    // blob.set composes put and then set. Fail only the second event: the
    // released per-emit swallow keeps `put` and commits the blob.
    inject_event_failure(&path, "blob:b", "set", "ABORT");

    let blob = db.blob("b").unwrap();
    blob.set_raw("k".into(), vec![1, 2, 3]).await.unwrap();
    assert_eq!(blob.get("k").await.unwrap(), vec![1, 2, 3]);
    let rows = history(&db, "blob:b").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["event"], "put");
    assert_eq!(rows[0]["payload"], json!({"key": "k"}));
}

#[tokio::test]
async fn an_explicit_emit_failure_reaches_the_caller() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("explicit-event-failure.db");
    let db = open(&path).await;
    let bus = db.events("manual").unwrap();
    inject_event_failure(&path, "manual", "tick", "ABORT");

    // Unlike an automatic notification, an explicit emit is the operation.
    assert!(bus.emit_raw(&envelope("tick", json!(1))).await.is_err());
    assert!(history(&db, "manual").await.is_empty());
}

#[tokio::test]
async fn an_event_rollback_failure_is_not_reported_as_success() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("auto-event-rollback.db");
    let db = open(&path).await;
    db.events("dict:d").unwrap();
    // RAISE(ROLLBACK) is database-wide: it discards the mutation too. The
    // library must report it, never a successful best-effort set.
    inject_event_failure(&path, "dict:d", "set", "ROLLBACK");

    assert!(db.dict("d").set("a", json!(1), None).await.is_err());
    assert!(db.dict("d").get("a").await.is_err());
    assert!(history(&db, "dict:d").await.is_empty());
}

#[tokio::test]
async fn an_event_failure_inside_an_explicit_transaction_still_commits_the_mutation() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("auto-event-explicit.db");
    let db = open(&path).await;
    db.events("dict:d").unwrap();
    inject_event_failure(&path, "dict:d", "set", "ABORT");

    let transaction = db.transaction().await.unwrap();
    transaction
        .dict("d")
        .set("a", json!(1), None)
        .await
        .unwrap();
    transaction.finish(true).await.unwrap();
    assert_eq!(db.dict("d").get("a").await.unwrap(), json!(1));
    assert!(history(&db, "dict:d").await.is_empty());

    // A rollback still suppresses the mutation and any event that wrote.
    let transaction = db.transaction().await.unwrap();
    transaction
        .dict("d")
        .set("b", json!(2), None)
        .await
        .unwrap();
    transaction.finish(false).await.unwrap();
    assert!(db.dict("d").get("b").await.is_err());
    assert!(history(&db, "dict:d").await.is_empty());
}

#[tokio::test]
async fn a_bus_callback_sees_an_automatic_event_after_commit() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto-live.db")).await;
    let stream = db.events("dict:d").unwrap().subscribe().await.unwrap();
    db.dict("d").set("a", json!(1), None).await.unwrap();
    let record = next(&stream).await;
    assert_eq!(record.event, "set");
    assert_eq!(record.payload, json!({"key": "a"}));
}

#[tokio::test]
async fn a_publish_subscriber_cannot_storm_the_bus() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto-storm.db")).await;
    db.events("dict:d").unwrap();
    db.events("channel:__events_dict:d__").unwrap();
    db.events("channel:__events_channel:__events_dict:d____")
        .unwrap();

    // An automatic event is an internal row, not a user publish: it does not
    // fire the bus channel's own publish event even when that bus is open.
    db.dict("d").set("a", json!(1), None).await.unwrap();
    let automatic = history(&db, "dict:d").await;
    assert_eq!(automatic.len(), 1);
    assert_eq!(automatic[0]["event"], "set");

    // A user emit through the bus is one channel publish, so the open channel
    // bus sees exactly one publish event, and the next level sees none from
    // that internal write.
    db.events("dict:d")
        .unwrap()
        .emit_raw(&envelope("manual", json!(1)))
        .await
        .unwrap();
    let publishes = history(&db, "channel:__events_dict:d__").await;
    assert_eq!(publishes.len(), 1);
    assert_eq!(publishes[0]["event"], "publish");
    assert!(
        history(&db, "channel:__events_channel:__events_dict:d____")
            .await
            .is_empty()
    );
}

fn reference_background_args(
    python: &Path,
    path: &Path,
    action: &str,
    ready: &Path,
    go: &Path,
    extra: &[&str],
) -> std::process::Child {
    Command::new(python)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/events_exchange_25.py"
        ))
        .arg(action)
        .arg(path)
        .arg(ready)
        .arg(go)
        .args(extra)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the 2.5 automatic-event reference")
}

fn reference_output(child: std::process::Child, what: &str) -> Value {
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{what} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap()
}

#[tokio::test]
#[ignore = "requires REFERENCE_PYTHON with beaver-db==2.5.0"]
async fn installed_25_receives_a_rust_automatic_event() {
    let python = PathBuf::from(std::env::var_os("REFERENCE_PYTHON").expect("set REFERENCE_PYTHON"));
    let directory = tempdir().unwrap();
    let path = directory.path().join("auto-rust-write.db");
    let ready = directory.path().join("ready");
    let go = directory.path().join("go");

    let child = reference_background(&python, &path, "auto-listen", &ready, &go);
    wait_for_file(&ready);
    {
        let db = open(&path).await;
        db.events("dict:x").unwrap();
        db.dict("x").set("k", json!({"n": 1}), None).await.unwrap();
    }
    std::fs::write(&go, "go").unwrap();
    let printed = reference_output(child, "2.5 auto-listen");
    assert_eq!(
        printed["received"],
        json!([{"event": "set", "payload": {"key": "k"}}])
    );
}

#[tokio::test]
#[ignore = "requires REFERENCE_PYTHON with beaver-db==2.5.0"]
async fn rust_receives_an_installed_25_automatic_event() {
    let python = PathBuf::from(std::env::var_os("REFERENCE_PYTHON").expect("set REFERENCE_PYTHON"));
    let directory = tempdir().unwrap();
    let path = directory.path().join("auto-rust-listen.db");
    let ready = directory.path().join("ready");
    let go = directory.path().join("go");

    let db = open(&path).await;
    let stream = db.events("dict:x").unwrap().subscribe().await.unwrap();
    let mut child = reference_background_args(&python, &path, "auto-write", &ready, &go, &[]);
    std::fs::write(&go, "go").unwrap();
    let record = next(&stream).await;
    assert_eq!(record.event, "set");
    assert_eq!(record.payload, json!({"key": "k"}));
    assert!(child.wait().unwrap().success());
}

#[tokio::test]
#[ignore = "requires REFERENCE_PYTHON with beaver-db==2.5.0"]
async fn an_installed_25_writer_without_a_bus_writes_nothing() {
    let python = PathBuf::from(std::env::var_os("REFERENCE_PYTHON").expect("set REFERENCE_PYTHON"));
    let directory = tempdir().unwrap();
    let path = directory.path().join("auto-cold.db");
    let ready = directory.path().join("ready");
    let go = directory.path().join("go");

    let db = open(&path).await;
    let stream = db.events("dict:x").unwrap().subscribe().await.unwrap();
    let mut child = reference_background_args(&python, &path, "auto-write", &ready, &go, &["1"]);
    std::fs::write(&go, "go").unwrap();
    assert!(child.wait().unwrap().success());
    assert!(
        tokio::time::timeout(Duration::from_millis(700), stream.next())
            .await
            .is_err(),
        "2.5 wrote an automatic event without opening its bus"
    );
    assert!(history(&db, "dict:x").await.is_empty());
}

#[tokio::test]
async fn automatic_events_cover_every_ported_manager() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto-all.db")).await;

    db.events("queue:q").unwrap();
    let queue = db.queue("q").unwrap();
    queue.put(json!({"x": 1}), 1.0).await.unwrap();
    queue.get(false, None).await.unwrap();
    let queued = history(&db, "queue:q").await;
    assert_eq!(
        queued
            .iter()
            .map(|row| row["event"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["put", "get"]
    );

    db.events("log:l").unwrap();
    let log = db.log("l").unwrap();
    log.append(json!({"x": 1})).await.unwrap();
    log.clear().await.unwrap();
    let logged = history(&db, "log:l").await;
    assert_eq!(logged[0]["payload"], json!({"data": {"x": 1}}));
    assert_eq!(logged[1]["event"], "clear");

    db.events("documents:d").unwrap();
    let docs = db.docs("d").unwrap();
    docs.index_raw("x".into(), r#"{"text":"hi"}"#.into(), true, false)
        .await
        .unwrap();
    docs.drop("x").await.unwrap();
    let documented = history(&db, "documents:d").await;
    assert_eq!(documented[0]["event"], "index");
    assert_eq!(documented[1]["payload"], json!({"target": "x"}));

    db.events("vectors:v").unwrap();
    let vectors = db.vectors("v").unwrap();
    vectors.set("a", vec![1.0, 0.0]).await.unwrap();
    vectors.delete("a").await.unwrap();
    let vectorized = history(&db, "vectors:v").await;
    assert_eq!(vectorized[0]["payload"], json!({"id": "a"}));
    assert_eq!(vectorized[1]["payload"], json!({"id": "a"}));

    db.events("graph:g").unwrap();
    let graph = db.graph("g").unwrap();
    graph
        .link("a".into(), "b".into(), "l".into(), None)
        .await
        .unwrap();
    graph.unlink("a", "b", "l").await.unwrap();
    let graphed = history(&db, "graph:g").await;
    assert_eq!(
        graphed[0]["payload"],
        json!({"source": "a", "target": "b", "label": "l"})
    );
    assert_eq!(graphed[1]["event"], "unlink");

    db.events("channel:c").unwrap();
    let channel = db.channel("c").unwrap();
    channel.publish(&json!({"x": 1})).await.unwrap();
    channel.clear().await.unwrap();
    let channelled = history(&db, "channel:c").await;
    assert_eq!(channelled[0]["payload"], json!({"payload": {"x": 1}}));
    assert_eq!(channelled[1]["event"], "clear");
}

async fn load_all_six(db: &Database) {
    use beaver_dict::{Format, LoadStrategy};
    use std::io::Cursor;

    db.events("dict:x").unwrap();
    db.dict("x")
        .import(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(
                r#"{"items":[{"key":"a","value":1},{"key":"b","value":2}]}"#,
            ),
        )
        .await
        .unwrap();
    db.events("list:x").unwrap();
    db.list("x")
        .load(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(r#"{"items":["a","b"]}"#),
        )
        .await
        .unwrap();
    db.events("queue:x").unwrap();
    db.queue("x")
        .unwrap()
        .load(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(
                r#"{"items":[{"priority":1.0,"timestamp":10,"data":{"a":1}},
                              {"priority":2.0,"timestamp":11,"data":{"b":2}}]}"#,
            ),
        )
        .await
        .unwrap();
    db.events("log:x").unwrap();
    db.log("x")
        .unwrap()
        .load(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(
                r#"{"items":[{"timestamp":10.0,"data":{"a":1}},
                              {"timestamp":11.0,"data":{"b":2}}]}"#,
            ),
        )
        .await
        .unwrap();
    db.events("blob:x").unwrap();
    db.blob("x")
        .unwrap()
        .load(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(
                r#"{"items":[{"key":"a","payload":"MQ=="},
                              {"key":"b","payload":"Mg=="}]}"#,
            ),
        )
        .await
        .unwrap();
    db.events("documents:x").unwrap();
    db.docs("x")
        .unwrap()
        .load(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(
                r#"{"items":[{"id":"a","body":{"text":"one"}},
                              {"id":"b","body":{"text":"two"}}]}"#,
            ),
        )
        .await
        .unwrap();
}

fn load_expected(topic: &str) -> Vec<(&'static str, Value)> {
    match topic {
        "dict" => vec![
            ("clear", json!({})),
            ("set", json!({"key": "a"})),
            ("set", json!({"key": "b"})),
        ],
        "list" => vec![("clear", json!({})), ("push", json!({})), ("push", json!({}))],
        "queue" => vec![("put", json!({})), ("put", json!({}))],
        "log" => vec![
            ("clear", json!({})),
            ("log", json!({"data": {"a": 1}})),
            ("log", json!({"data": {"b": 2}})),
        ],
        "blob" => vec![
            ("clear", json!({})),
            ("put", json!({"key": "a"})),
            ("put", json!({"key": "b"})),
        ],
        "documents" => vec![("index", json!({})), ("index", json!({}))],
        other => panic!("no load expectation for {other}"),
    }
}

#[tokio::test]
#[ignore = "requires REFERENCE_PYTHON with beaver-db==2.5.0"]
async fn installed_25_receives_rust_load_events() {
    let python = PathBuf::from(std::env::var_os("REFERENCE_PYTHON").expect("set REFERENCE_PYTHON"));
    let directory = tempdir().unwrap();
    let path = directory.path().join("load-rust-write.db");
    let ready = directory.path().join("ready");
    let go = directory.path().join("go");

    let child = reference_background_args(&python, &path, "load-listen", &ready, &go, &[]);
    wait_for_file(&ready);
    {
        let db = open(&path).await;
        load_all_six(&db).await;
    }
    std::fs::write(&go, "go").unwrap();
    let printed = reference_output(child, "2.5 load-listen");
    assert_eq!(
        printed["received"],
        json!({
            "dict": [
                {"event": "clear", "payload": {}},
                {"event": "set", "payload": {"key": "a"}},
                {"event": "set", "payload": {"key": "b"}},
            ],
            "list": [
                {"event": "clear", "payload": {}},
                {"event": "push", "payload": {}},
                {"event": "push", "payload": {}},
            ],
            "queue": [
                {"event": "put", "payload": {}},
                {"event": "put", "payload": {}},
            ],
            "log": [
                {"event": "clear", "payload": {}},
                {"event": "log", "payload": {"data": {"a": 1}}},
                {"event": "log", "payload": {"data": {"b": 2}}},
            ],
            "blob": [
                {"event": "clear", "payload": {}},
                {"event": "put", "payload": {"key": "a"}},
                {"event": "put", "payload": {"key": "b"}},
            ],
            "docs": [
                {"event": "index", "payload": {}},
                {"event": "index", "payload": {}},
            ],
        })
    );
}

#[tokio::test]
#[ignore = "requires REFERENCE_PYTHON with beaver-db==2.5.0"]
async fn rust_receives_installed_25_load_events() {
    let python = PathBuf::from(std::env::var_os("REFERENCE_PYTHON").expect("set REFERENCE_PYTHON"));
    let directory = tempdir().unwrap();
    let path = directory.path().join("load-rust-listen.db");
    let ready = directory.path().join("ready");
    let go = directory.path().join("go");

    let db = open(&path).await;
    let mut streams = Vec::new();
    for topic in ["dict", "list", "queue", "log", "blob", "documents"] {
        streams.push((
            topic,
            db.events(&format!("{topic}:x")).unwrap().subscribe().await.unwrap(),
        ));
    }
    let mut child = reference_background_args(&python, &path, "load-write", &ready, &go, &[]);
    wait_for_file(&ready);
    std::fs::write(&go, "go").unwrap();
    for (topic, stream) in &streams {
        for (event, payload) in load_expected(topic) {
            let record = next(stream).await;
            assert_eq!(record.event, event, "{topic}");
            assert_eq!(record.payload, payload, "{topic}");
        }
    }
    assert!(child.wait().unwrap().success());
}

#[tokio::test]
async fn automatic_pop_covers_live_expired_missing_and_cold_paths() {
    use tokio::time::{Duration, sleep};

    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto-pop.db")).await;
    db.events("dict:d").unwrap();
    let dict = db.dict("d");

    dict.set("a", json!(1), None).await.unwrap();
    assert_eq!(dict.pop("a", json!(null)).await.unwrap(), json!(1));
    assert_eq!(dict.pop("missing", json!(null)).await.unwrap(), json!(null));
    dict.set("e", json!(2), Some(0.001)).await.unwrap();
    sleep(Duration::from_millis(10)).await;
    assert_eq!(dict.pop("e", json!(null)).await.unwrap(), json!(null));

    let cold = db.dict("cold");
    cold.set("x", json!(1), None).await.unwrap();
    assert_eq!(cold.pop("x", json!(null)).await.unwrap(), json!(1));
}

#[tokio::test]
async fn automatic_raw_append_covers_blob_and_log_load_branches() {
    use beaver_dict::LoadStrategy;

    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto-load-append-raw.db")).await;

    db.events("blob:b").unwrap();
    db.blob("b")
        .unwrap()
        .load_raw(LoadStrategy::Append, vec![("a".into(), vec![1], None)])
        .await
        .unwrap();
    let rows = history(&db, "blob:b").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["event"], "put");

    db.events("log:l").unwrap();
    db.log("l")
        .unwrap()
        .load_raw(LoadStrategy::Append, vec![(Some(1.0), "not-json".into())])
        .await
        .unwrap();
    assert!(history(&db, "log:l").await.is_empty());
    db.log("l")
        .unwrap()
        .load_raw(LoadStrategy::Append, vec![(Some(2.0), r#"{"a":1}"#.into())])
        .await
        .unwrap();
    let rows = history(&db, "log:l").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["payload"], json!({"data": {"a": 1}}));
}

#[tokio::test]
async fn automatic_queue_get_empty_with_a_bus_writes_nothing() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("auto-queue-empty.db")).await;
    db.events("queue:q").unwrap();
    let queue = db.queue("q").unwrap();
    assert!(queue.get(false, None).await.is_err());
    assert!(history(&db, "queue:q").await.is_empty());
}
