//! Open a Rust-produced 1.x copy with the 3.0 engine and read every modality.

use beaver_dict::{Database, LogRange, migrate_database, plan_migration};
use rusqlite::Connection;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};

const DDL: &str = r#"
CREATE TABLE beaver_blobs (
    store_name TEXT NOT NULL, key TEXT NOT NULL, data BLOB NOT NULL,
    metadata TEXT, PRIMARY KEY (store_name, key));
CREATE TABLE beaver_collection_versions (
    collection_name TEXT PRIMARY KEY, base_version INTEGER NOT NULL DEFAULT 0);
CREATE TABLE beaver_collections (
    collection TEXT NOT NULL, item_id TEXT NOT NULL, item_vector BLOB,
    metadata TEXT, PRIMARY KEY (collection, item_id));
CREATE TABLE beaver_dicts (
    dict_name TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
    expires_at REAL, PRIMARY KEY (dict_name, key));
CREATE TABLE beaver_edges (
    collection TEXT NOT NULL, source_item_id TEXT NOT NULL,
    target_item_id TEXT NOT NULL, label TEXT NOT NULL, metadata TEXT,
    PRIMARY KEY (collection, source_item_id, target_item_id, label));
CREATE VIRTUAL TABLE beaver_fts_index USING fts5(
    collection, item_id, field_path, field_content, tokenize = 'porter');
CREATE TABLE beaver_lists (
    list_name TEXT NOT NULL, item_order REAL NOT NULL, item_value TEXT NOT NULL,
    PRIMARY KEY (list_name, item_order));
CREATE TABLE beaver_lock_waiters (
    lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL, requested_at REAL NOT NULL,
    expires_at REAL NOT NULL, PRIMARY KEY (lock_name, requested_at));
CREATE TABLE beaver_logs (
    log_name TEXT NOT NULL, timestamp REAL NOT NULL, data TEXT NOT NULL,
    PRIMARY KEY (log_name, timestamp));
CREATE TABLE beaver_manager_versions (
    namespace TEXT PRIMARY KEY, version INTEGER NOT NULL DEFAULT 0);
CREATE TABLE beaver_priority_queues (
    queue_name TEXT NOT NULL, priority REAL NOT NULL, timestamp REAL NOT NULL,
    data TEXT NOT NULL);
CREATE TABLE beaver_pubsub_log (
    timestamp REAL PRIMARY KEY, channel_name TEXT NOT NULL,
    message_payload TEXT NOT NULL);
CREATE TABLE beaver_sketches (
    name TEXT PRIMARY KEY, type TEXT NOT NULL, capacity INTEGER NOT NULL,
    error_rate REAL NOT NULL, data BLOB NOT NULL);
CREATE TABLE beaver_trigrams (
    collection TEXT NOT NULL, item_id TEXT NOT NULL, field_path TEXT NOT NULL,
    trigram TEXT NOT NULL, PRIMARY KEY (collection, field_path, trigram, item_id));
CREATE TABLE beaver_vector_change_log (
    log_id INTEGER PRIMARY KEY AUTOINCREMENT, collection_name TEXT NOT NULL,
    item_id TEXT NOT NULL, operation_type INTEGER NOT NULL);
"#;

fn fixture(directory: &Path) -> PathBuf {
    let path = directory.join("legacy.db");
    let connection = Connection::open(&path).unwrap();
    connection.execute_batch(DDL).unwrap();
    connection
        .execute_batch(
            r#"
INSERT INTO beaver_dicts VALUES ('__metadata__', 'version', '"1.3.0"', NULL);
INSERT INTO beaver_dicts VALUES ('settings', 'theme', '"dark"', NULL);
INSERT INTO beaver_lists VALUES ('events', 1.0, '"first"');
INSERT INTO beaver_lists VALUES ('events', 2.0, '"second"');
INSERT INTO beaver_collections VALUES
    ('chunks', 'item-1', x'0000803f00000040',
     '{"doc_name": "letter.pdf", "content": "Habana lorem ipsum"}');
INSERT INTO beaver_logs VALUES ('audit', 1.5, '{"actor":"ana"}');
INSERT INTO beaver_blobs VALUES ('media', 'k1', x'0001ff', '{"n":1}');
INSERT INTO beaver_sketches VALUES ('seen', 'approx_set', 1000, 0.01, x'01020304');
INSERT INTO beaver_edges VALUES ('g', 'a', 'b', 'knows', '{"w":1}');
"#,
        )
        .unwrap();
    path
}

#[tokio::test]
async fn a_rust_consumer_reads_every_supported_modality_from_the_copy() {
    let directory = tempfile::tempdir().unwrap();
    let source = fixture(directory.path());
    let destination = directory.path().join("copy.db");
    let before = fs::read(&source).unwrap();

    let plan = plan_migration(&source).unwrap();
    assert_eq!(plan.dicts["settings"], 1);
    assert_eq!(plan.lists["events"], 2);
    assert_eq!(plan.documents["chunks"], 1);
    assert_eq!(plan.vectors["chunks"], 1);
    assert_eq!(plan.copied["beaver_sketches"], 1);
    assert_eq!(plan.legacy_version, "1.3.0");

    let report = migrate_database(&source, &destination).unwrap();
    assert_eq!(report.total_rows(), plan.total_rows());
    assert_eq!(fs::read(&source).unwrap(), before);

    let db = Database::open(destination.to_string_lossy().into_owned())
        .await
        .unwrap();
    assert_eq!(db.dict("settings").get("theme").await.unwrap(), json!("dark"));
    assert_eq!(db.list("events").count().await.unwrap(), 2);
    assert_eq!(db.list("events").get(0).await.unwrap(), json!("first"));
    let log = db.log("audit").unwrap();
    let rows = log.range(LogRange::new()).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].data, json!({"actor": "ana"}));
    assert_eq!(db.blob("media").unwrap().get("k1").await.unwrap(), vec![0, 1, 255]);
    let doc = db.docs("chunks").unwrap().get_raw("item-1").await.unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&doc.body).unwrap(),
        json!({"doc_name": "letter.pdf", "content": "Habana lorem ipsum"})
    );
    assert_eq!(
        db.vectors("chunks").unwrap().get("item-1").await.unwrap(),
        vec![1.0, 2.0]
    );
    let edge = db.graph("g").unwrap().get("a", "b", "knows").await.unwrap();
    assert_eq!(edge.metadata.as_deref(), Some("{\"w\":1}"));

    // The 3.0 writable open moves the 2.5 sketch aside instead of reading its
    // bare payload; the migration preserved exactly those bytes.
    assert!(db.sketch_value("seen").await.unwrap().is_none());
    assert_eq!(
        db.legacy_sketches().await.unwrap(),
        vec![("seen".to_string(), 4)]
    );

    drop(db);
    let version: i64 = Connection::open(&destination)
        .unwrap()
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 1);
}
