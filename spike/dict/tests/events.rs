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
