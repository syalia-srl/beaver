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

#[tokio::test]
async fn a_large_legacy_list_becomes_a_compact_writable_run() {
    let directory = tempfile::tempdir().unwrap();
    let source = fixture(directory.path());
    let sizes = [
        ("empty", 0usize),
        ("single", 1),
        ("small", 3),
        ("batch-499", 499),
        ("batch-500", 500),
        ("batch-501", 501),
        ("bulk", 30_000),
    ];

    let connection = Connection::open(&source).unwrap();
    connection.execute("BEGIN", []).unwrap();
    for (name, size) in sizes {
        let mut insert = connection
            .prepare("INSERT INTO beaver_lists VALUES (?1, ?2, ?3)")
            .unwrap();
        for index in 0..size {
            insert
                .execute(rusqlite::params![
                    name,
                    index as f64 + 1.0,
                    format!("\"item-{index:05}\"")
                ])
                .unwrap();
        }
    }
    connection
        .execute_batch(
            r#"
INSERT INTO beaver_dicts VALUES ('keep', 'a', '"one"', NULL);
INSERT INTO beaver_dicts VALUES ('keep', 'z', '"two"', 12.5);
INSERT INTO beaver_blobs VALUES ('keep', 'blob-id', x'00ff', '{"id":"blob-id"}');
INSERT INTO beaver_logs VALUES ('keep', 42.5, '{"id":"log-42"}');
INSERT INTO beaver_collections VALUES ('keep', 'doc-id', x'0000803f', '{"content":"kept"}');
INSERT INTO beaver_priority_queues VALUES ('keep', 5.0, 9.0, '"queued"');
INSERT INTO beaver_sketches VALUES ('keep', 'approx_set', 1000, 0.01, x'01020304');
INSERT INTO beaver_edges VALUES ('keep', 'edge-a', 'edge-b', 'knows', NULL);
"#,
        )
        .unwrap();
    connection.execute("COMMIT", []).unwrap();
    drop(connection);

    let destination = directory.path().join("copy.db");
    let report = migrate_database(&source, &destination).unwrap();
    for (name, size) in sizes {
        if size > 0 {
            assert_eq!(report.lists[name], size as u64, "{name}");
        }
    }
    assert!(!report.lists.contains_key("empty"));

    let raw = Connection::open(&destination).unwrap();
    for (name, size) in sizes {
        let (count, bytes, longest): (i64, i64, i64) = raw
            .query_row(
                "SELECT count(*), coalesce(sum(length(item_order)), 0), \
                 coalesce(max(length(item_order)), 0) \
                 FROM __beaver_lists__ WHERE list_name = ?1",
                [name],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let width = match size {
            0 => 0,
            1..=1_798 => 2,
            _ => 3,
        };
        assert_eq!(count, size as i64, "{name}");
        assert_eq!(bytes, (size * width) as i64, "{name}");
        assert_eq!(longest, width as i64, "{name}");
    }

    let keys = |name: &str| -> Vec<String> {
        let connection = Connection::open(&destination).unwrap();
        let mut statement = connection
            .prepare(
                "SELECT item_order FROM __beaver_lists__ WHERE list_name = ?1 \
                 ORDER BY item_order",
            )
            .unwrap();
        statement
            .query_map([name], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(keys("empty"), Vec::<String>::new());
    assert_eq!(keys("single"), ["21"]);
    assert_eq!(keys("small"), ["21", "23", "25"]);
    assert_eq!(keys("batch-499")[..3], ["21", "23", "25"]);
    assert_eq!(keys("batch-499"), keys("batch-501")[..499]);
    assert_eq!(keys("batch-500"), keys("batch-501")[..500]);
    let bulk = keys("bulk");
    assert_eq!(bulk.len(), 30_000);
    assert_eq!(bulk[..3], ["201", "203", "205"]);
    assert_eq!(bulk.last().map(String::as_str), Some("Hbj"));

    // The other tables and their identifiers are untouched.
    assert_eq!(
        raw.query_row(
            "SELECT value FROM __beaver_dicts__ WHERE key='z'",
            [],
            |row| { row.get::<_, String>(0) }
        )
        .unwrap(),
        "\"two\""
    );
    for (sql, expected) in [
        (
            "SELECT key FROM __beaver_blobs__ WHERE store_name='keep'",
            "blob-id",
        ),
        (
            "SELECT log_name FROM __beaver_logs__ WHERE log_name='keep' AND timestamp=42.5",
            "keep",
        ),
        (
            "SELECT item_id FROM __beaver_documents__ WHERE collection='keep'",
            "doc-id",
        ),
        (
            "SELECT item_id FROM __beaver_vectors__ WHERE collection='keep'",
            "doc-id",
        ),
        (
            "SELECT source_item_id FROM __beaver_edges__ WHERE collection='keep' AND label='knows'",
            "edge-a",
        ),
        (
            "SELECT name FROM __beaver_sketches__ WHERE name='keep'",
            "keep",
        ),
    ] {
        let found: String = raw.query_row(sql, [], |row| row.get(0)).unwrap();
        assert_eq!(found, expected, "{sql}");
    }
    drop(raw);

    let db = Database::open(destination.to_string_lossy().into_owned())
        .await
        .unwrap();
    let bulk = db.list("bulk");
    bulk.push(json!("tail")).await.unwrap();
    bulk.prepend(json!("head")).await.unwrap();
    bulk.insert(0, json!("front")).await.unwrap();
    bulk.insert(1, json!("second")).await.unwrap();
    bulk.insert(i64::MAX, json!("last")).await.unwrap();
    bulk.insert(15_000, json!("middle")).await.unwrap();
    let values: Vec<_> = bulk.iter().await.unwrap().collect();
    assert_eq!(values.len(), 30_006);
    assert_eq!(values[0], json!("front"));
    assert_eq!(values[1], json!("second"));
    assert_eq!(values[2], json!("head"));
    assert_eq!(values[3], json!("item-00000"));
    assert_eq!(values[15_000], json!("middle"));
    assert_eq!(values[values.len() - 1], json!("last"));
    assert_eq!(values[values.len() - 2], json!("tail"));
    assert!(db.list("empty").count().await.unwrap() == 0);
    db.list("empty").push(json!(1)).await.unwrap();
    db.list("empty").prepend(json!(0)).await.unwrap();
    let empty: Vec<_> = db.list("empty").iter().await.unwrap().collect();
    assert_eq!(empty, [json!(0), json!(1)]);
}

#[test]
fn real_list_recovery_rejects_path_aliases_and_allows_retry() {
    use beaver_dict::{Error, MigrateCancellation, recover_real_lists, recover_real_lists_with};

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("rc3.db");
    let alias = dir.path().join("alias.db");
    let output = dir.path().join("copy.db");
    let writer = Connection::open(&source).unwrap();
    writer.execute_batch(include_str!("fixtures/beaver-2.0rc3.sql")).unwrap();
    writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        INSERT INTO __beaver_lists__ VALUES ('a', 1.25, '42'); BEGIN;").unwrap();
    let value: String = writer.query_row("SELECT item_value FROM __beaver_lists__", [], |row| row.get(0)).unwrap();
    assert_eq!(value, "42");
    let paths = ["rc3.db", "rc3.db-wal", "rc3.db-shm"].map(|name| dir.path().join(name));
    // Keep these descriptors open while SQLite owns the POSIX locks.
    use std::io::{Read, Seek};
    let mut files = paths.map(|p| fs::File::open(p).unwrap());
    let mut bytes = || std::array::from_fn::<_, 3, _>(|index| {
        let file = &mut files[index];
        file.rewind().unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        bytes
    });
    let before = bytes();
    assert!(before[1].len() > 32);
    fs::hard_link(&source, &alias).unwrap();
    assert!(matches!(recover_real_lists(&alias, &output), Err(Error::AmbiguousSource(_))));
    assert!(!dir.path().join("alias.db-shm").exists());
    assert!(!output.exists());
    fs::remove_file(alias).unwrap();
    let nested = dir.path().join("nested");
    fs::create_dir(&nested).unwrap();
    let source_alias = nested.join("..").join("rc3.db");
    for name in ["rc3.db-journal", "rc3.db-mj123abc9ff"] {
        let destination = nested.join("..").join(name);
        assert!(matches!(recover_real_lists(&source_alias, &destination), Err(Error::Invalid(_))));
        assert!(!destination.exists());
    }
    #[cfg(windows)]
    for name in ["RC3.DB-JOURNAL", "RC3.DB-MJ123ABC9FF", "rc3.db-wal:stream", "rc3.db-journal."] {
        let destination = nested.join("..").join(name);
        assert!(matches!(recover_real_lists(&source_alias, &destination), Err(Error::Invalid(_))), "{name}");
        assert!(!destination.exists());
    }
    let cancel = MigrateCancellation::default();
    cancel.cancel();
    assert!(matches!(recover_real_lists_with(&source, &output, &cancel), Err(Error::Cancelled)));
    assert!(!output.exists());
    assert_eq!(recover_real_lists(&source_alias, &output).unwrap(), 1);
    assert_eq!(bytes(), before);
    drop(writer);
}
