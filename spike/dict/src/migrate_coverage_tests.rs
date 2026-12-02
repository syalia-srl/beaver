use crate::Error;
use crate::migrate::*;
use rusqlite::Connection;
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const LEGACY_DDL: &str = r#"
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

fn fixture() -> (TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("legacy.db");
    let connection = Connection::open(&path).unwrap();
    connection.execute_batch(LEGACY_DDL).unwrap();
    connection
        .execute(
            "INSERT INTO beaver_dicts VALUES ('__metadata__', 'version', '\"1.3.0\"', NULL)",
            [],
        )
        .unwrap();
    (directory, path)
}

fn populate(path: &Path) {
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch(
            r#"
INSERT INTO beaver_dicts VALUES ('settings', 'theme', '"dark"', NULL);
INSERT INTO beaver_dicts VALUES ('settings', 'lang', '"es"', 123.5);
INSERT INTO beaver_dicts VALUES ('__security__', 'salt', '"s"', NULL);
INSERT INTO beaver_lists VALUES ('events', 1.0, '"first"');
INSERT INTO beaver_lists VALUES ('events', 2.0, '"second"');
INSERT INTO beaver_lists VALUES ('events', 3.0, '"third"');
INSERT INTO beaver_collections VALUES
    ('chunks', 'item-1', x'0000803f00000040',
     '{"doc_name": "letter.pdf", "content": "Habana lorem ipsum", "nested": {"tag": "café"}, "ignored": 7}');
INSERT INTO beaver_collections VALUES ('chunks', 'item-2', NULL,
     '{"content": "no vector here"}');
INSERT INTO beaver_collections VALUES ('chunks', 'item-3', x'0000803f', 'not-json');
INSERT INTO beaver_collections VALUES ('chunks', 'item-4', x'00000040', NULL);
INSERT INTO beaver_logs VALUES ('audit', 1.5, '{"actor":"ana"}');
INSERT INTO beaver_blobs VALUES ('media', 'k1', x'0001ff', '{"n":1}');
INSERT INTO beaver_priority_queues VALUES ('jobs', 1.0, 2.0, '"first"');
INSERT INTO beaver_sketches VALUES ('seen', 'approx_set', 1000, 0.01, x'01020304');
INSERT INTO beaver_edges VALUES ('g', 'a', 'b', 'knows', '{"w":1}');
INSERT INTO beaver_trigrams VALUES ('chunks', 'item-1', 'content', 'hab');
INSERT INTO beaver_manager_versions VALUES ('x', 3);
INSERT INTO beaver_collection_versions VALUES ('y', 1);
INSERT INTO beaver_vector_change_log (collection_name, item_id, operation_type)
    VALUES ('z', 'i', 1);
INSERT INTO beaver_lock_waiters VALUES ('l', 'w', 1.0, 2.0);
INSERT INTO beaver_pubsub_log VALUES (1.0, 'c', 'm');
"#,
        )
        .unwrap();
}

fn tables(path: &Path) -> Vec<String> {
    let connection = Connection::open(path).unwrap();
    let mut statement = connection
        .prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn reports_and_copies_every_supported_modality() {
    let (directory, source) = fixture();
    populate(&source);
    let destination = directory.path().join("copy.db");

    let plan = plan_migration(&source).unwrap();
    assert!(plan.dry_run);
    assert_eq!(plan.destination, None);
    assert_eq!(plan.legacy_version, "1.3.0");
    assert_eq!(plan.dicts["settings"], 2);
    assert_eq!(plan.dicts["__security__"], 1);
    assert_eq!(plan.lists["events"], 3);
    assert_eq!(plan.documents["chunks"], 4);
    assert_eq!(plan.vectors["chunks"], 3);
    assert_eq!(plan.copied["beaver_logs"], 1);
    assert_eq!(plan.copied["beaver_blobs"], 1);
    assert_eq!(plan.copied["beaver_priority_queues"], 1);
    assert_eq!(plan.copied["beaver_sketches"], 1);
    assert_eq!(plan.copied["beaver_edges"], 1);
    assert_eq!(plan.rebuilt["beaver_fts_index"], REBUILT[0].1);
    assert_eq!(plan.rebuilt["beaver_trigrams"], REBUILT[1].1);
    assert!(plan.dropped["beaver_manager_versions"].contains("1 rows"));
    assert!(!plan.split_brain);
    assert_eq!(plan.total_rows(), 2 + 1 + 3 + 4 + 3 + 5);

    let report = migrate_database(&source, &destination).unwrap();
    assert!(!report.dry_run);
    assert_eq!(report.destination.as_deref(), destination.to_str());
    assert_eq!(report.total_rows(), plan.total_rows());

    let names = tables(&destination);
    assert!(!names.iter().any(|name| LEGACY_1X_TABLES.contains(&name.as_str())));
    for table in [
        "__beaver_dicts__",
        "__beaver_lists__",
        "__beaver_documents__",
        "__beaver_vectors__",
        "__beaver_blobs__",
        "__beaver_logs__",
        "__beaver_priority_queues__",
        "__beaver_sketches__",
        "__beaver_edges__",
        "__beaver_trigrams__",
    ] {
        assert!(names.contains(&table.to_string()), "missing {table}");
    }

    let connection = Connection::open(&destination).unwrap();
    assert_eq!(
        connection
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    let value: String = connection
        .query_row(
            "SELECT value FROM __beaver_dicts__ WHERE dict_name='settings' AND key='theme'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, "\"dark\"");
    let expires: Option<f64> = connection
        .query_row(
            "SELECT expires_at FROM __beaver_dicts__ WHERE key='lang'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(expires, Some(123.5));
    let metadata_rows: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM __beaver_dicts__ WHERE dict_name='__metadata__'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(metadata_rows, 0);

    let listed: Vec<String> = {
        let mut statement = connection
            .prepare("SELECT item_value FROM __beaver_lists__ ORDER BY item_order")
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(listed, vec!["\"first\"", "\"second\"", "\"third\""]);
    let keys: Vec<String> = {
        let mut statement = connection
            .prepare("SELECT item_order FROM __beaver_lists__ ORDER BY item_order")
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted);
    assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));

    let fts: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM __beaver_fts_index__ WHERE __beaver_fts_index__ MATCH 'habana'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fts, 1);
    let trigrams: i64 = connection
        .query_row("SELECT COUNT(*) FROM __beaver_trigrams__", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(trigrams > 0);

    let vector: Vec<u8> = connection
        .query_row(
            "SELECT vector FROM __beaver_vectors__ WHERE item_id='item-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(vector, vec![0, 0, 128, 63, 0, 0, 0, 64]);
    let vector_metadata: String = connection
        .query_row(
            "SELECT metadata FROM __beaver_vectors__ WHERE item_id='item-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(vector_metadata.contains("letter.pdf"));

    let invalid_doc: String = connection
        .query_row(
            "SELECT data FROM __beaver_documents__ WHERE item_id='item-3'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(invalid_doc, "not-json");
    let fts_invalid: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM __beaver_fts_index__ WHERE item_id='item-3'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fts_invalid, 0);
    let null_metadata: Option<String> = connection
        .query_row(
            "SELECT metadata FROM __beaver_vectors__ WHERE item_id='item-4'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(null_metadata, None);

    let sketch: Vec<u8> = connection
        .query_row("SELECT data FROM __beaver_sketches__ WHERE name='seen'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(sketch, vec![1, 2, 3, 4]);
    let blob: Vec<u8> = connection
        .query_row("SELECT data FROM __beaver_blobs__ WHERE key='k1'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(blob, vec![0, 1, 255]);
}

#[test]
fn dry_run_writes_nothing_beside_the_source_or_destination() {
    let (directory, source) = fixture();
    populate(&source);
    let before: Vec<_> = fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    let report = plan_migration(&source).unwrap();
    assert!(report.dry_run);
    let after: Vec<_> = fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(before, after);
    assert!(!directory.path().join("legacy.db.migrated").exists());
}

#[test]
fn refuses_split_brain_and_describes_both_sides_on_a_dry_run() {
    let (directory, source) = fixture();
    populate(&source);
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE __beaver_dicts__ (
                dict_name TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
                expires_at REAL, PRIMARY KEY (dict_name, key));
             INSERT INTO __beaver_dicts__ VALUES ('settings', 'theme', '\"light\"', NULL);
             CREATE TABLE __beaver_manager_versions__ (
                namespace TEXT PRIMARY KEY, version INTEGER NOT NULL DEFAULT 0);
             INSERT INTO __beaver_manager_versions__ VALUES ('m', 1);",
        )
        .unwrap();
    drop(connection);

    let report = plan_migration(&source).unwrap();
    assert!(report.split_brain);
    assert_eq!(report.modern["dicts"]["settings"], 1);
    assert_eq!(report.modern["other tables"]["__beaver_manager_versions__"], 1);

    let destination = directory.path().join("copy.db");
    let error = migrate_database(&source, &destination).unwrap_err();
    assert!(matches!(error, Error::LegacySchema(_)));
    assert!(error.to_string().contains("SPLIT-BRAIN"));
    assert!(!destination.exists());
}

#[test]
fn refuses_a_source_without_legacy_tables() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("plain.db");
    let connection = Connection::open(&source).unwrap();
    connection.execute_batch("CREATE TABLE app (id INTEGER)").unwrap();
    drop(connection);
    let error = plan_migration(&source).unwrap_err();
    assert!(error.to_string().contains("no beaver 1.x tables"));
    let destination = directory.path().join("copy.db");
    let error = migrate_database(&source, &destination).unwrap_err();
    assert!(matches!(error, Error::LegacySchema(_)));
    assert!(!destination.exists());
}

#[test]
fn refuses_an_existing_destination_and_a_retry_succeeds() {
    let (directory, source) = fixture();
    populate(&source);
    let destination = directory.path().join("copy.db");
    fs::write(&destination, b"occupied").unwrap();
    let error = migrate_database(&source, &destination).unwrap_err();
    assert!(matches!(error, Error::DestinationExists(_)));
    assert_eq!(fs::read(&destination).unwrap(), b"occupied");
    fs::remove_file(&destination).unwrap();
    migrate_database(&source, &destination).unwrap();
    assert!(destination.is_file());
}

#[test]
fn refuses_unexpected_legacy_columns_before_writing() {
    let (directory, source) = fixture();
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "DROP TABLE beaver_lists;
             CREATE TABLE beaver_lists (
                list_name TEXT NOT NULL, item_order REAL NOT NULL);",
        )
        .unwrap();
    drop(connection);
    let destination = directory.path().join("copy.db");
    let error = plan_migration(&source).unwrap_err();
    assert!(matches!(error, Error::UnsupportedSchema(_)));
    assert!(error.to_string().contains("beaver_lists"));
    let error = migrate_database(&source, &destination).unwrap_err();
    assert!(matches!(error, Error::UnsupportedSchema(_)));
    assert!(!destination.exists());
}

#[test]
fn preserves_order_past_the_float_midpoint_limit() {
    let (directory, source) = fixture();
    let connection = Connection::open(&source).unwrap();
    for index in 0..200 {
        connection
            .execute(
                "INSERT INTO beaver_lists VALUES ('big', ?1, ?2)",
                rusqlite::params![index as f64 + 1.0, format!("\"item-{index:03}\"")],
            )
            .unwrap();
    }
    drop(connection);
    let destination = directory.path().join("copy.db");
    migrate_database(&source, &destination).unwrap();
    let connection = Connection::open(&destination).unwrap();
    let values: Vec<String> = {
        let mut statement = connection
            .prepare("SELECT item_value FROM __beaver_lists__ ORDER BY item_order")
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        values,
        (0..200)
            .map(|index| format!("\"item-{index:03}\""))
            .collect::<Vec<_>>()
    );
}

#[test]
fn reads_a_live_wal_by_snapshot_without_changing_the_source() {
    let (directory, source) = fixture();
    populate(&source);
    let writer = Connection::open(&source).unwrap();
    writer.pragma_update(None, "journal_mode", "wal").unwrap();
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    writer
        .execute(
            "INSERT INTO beaver_dicts VALUES ('late', 'written', '\"in-wal\"', NULL)",
            [],
        )
        .unwrap();
    let wal = source.with_extension("db-wal");
    assert!(wal.exists());
    let main_before = fs::read(&source).unwrap();
    let wal_before = fs::read(&wal).unwrap();

    let destination = directory.path().join("copy.db");
    migrate_database(&source, &destination).unwrap();
    assert_eq!(fs::read(&source).unwrap(), main_before);
    assert_eq!(fs::read(&wal).unwrap(), wal_before);
    drop(writer);

    let connection = Connection::open(&destination).unwrap();
    let value: String = connection
        .query_row(
            "SELECT value FROM __beaver_dicts__ WHERE dict_name='late'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, "\"in-wal\"");
}

#[test]
fn opens_a_sealed_wal_mode_source_through_the_sealed_fallback() {
    let (directory, source) = fixture();
    populate(&source);
    let connection = Connection::open(&source).unwrap();
    connection.pragma_update(None, "journal_mode", "wal").unwrap();
    connection
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(connection);
    let shm = source.with_extension("db-shm");
    let _ = fs::remove_file(&shm);
    let wal = source.with_extension("db-wal");
    if wal.exists() {
        assert_eq!(fs::metadata(&wal).unwrap().len(), 0);
    }
    let mode = fs::metadata(&source).unwrap().permissions().mode();
    let directory_mode = fs::metadata(directory.path()).unwrap().permissions().mode();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o555)).unwrap();
    let destination = tempfile::tempdir().unwrap();
    let target = destination.path().join("copy.db");
    let result = migrate_database(&source, &target);
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(directory_mode)).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(mode)).unwrap();
    result.unwrap();
    assert!(target.is_file());
}

#[test]
fn refuses_a_hot_wal_on_sealed_media() {
    let (_directory, source) = fixture();
    populate(&source);
    let writer = Connection::open(&source).unwrap();
    writer.pragma_update(None, "journal_mode", "wal").unwrap();
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    writer
        .execute(
            "INSERT INTO beaver_dicts VALUES ('late', 'written', '\"in-wal\"', NULL)",
            [],
        )
        .unwrap();
    let sealed = tempfile::tempdir().unwrap();
    fs::copy(&source, sealed.path().join("sealed.db")).unwrap();
    fs::copy(
        source.with_extension("db-wal"),
        sealed.path().join("sealed.db-wal"),
    )
    .unwrap();
    let sealed_source = sealed.path().join("sealed.db");
    fs::set_permissions(sealed.path(), fs::Permissions::from_mode(0o555)).unwrap();
    let destination = tempfile::tempdir().unwrap();
    let error = migrate_database(&sealed_source, destination.path().join("copy.db")).unwrap_err();
    fs::set_permissions(sealed.path(), fs::Permissions::from_mode(0o755)).unwrap();
    drop(writer);
    assert!(matches!(error, Error::ReadOnlyUnavailable(_)));
    assert!(error.to_string().contains("-wal sidecar"));
}

#[test]
fn reads_the_legacy_version_stamp_or_reports_unknown() {
    let (_directory, source) = fixture();
    let connection = Connection::open(&source).unwrap();
    connection
        .execute(
            "UPDATE beaver_dicts SET value='not-json' WHERE dict_name='__metadata__'",
            [],
        )
        .unwrap();
    drop(connection);
    assert_eq!(plan_migration(&source).unwrap().legacy_version, "not-json");

    let connection = Connection::open(&source).unwrap();
    connection
        .execute("DELETE FROM beaver_dicts WHERE dict_name='__metadata__'", [])
        .unwrap();
    drop(connection);
    assert_eq!(plan_migration(&source).unwrap().legacy_version, "unknown");
}

#[test]
fn helper_predicates_and_serialization_are_consistent() {
    let (_directory, source) = fixture();
    let connection = Connection::open(&source).unwrap();
    let names = table_names(&connection).unwrap();
    assert!(legacy_tables(&names).contains(&"beaver_dicts".to_string()));
    assert!(modern_tables(&names).is_empty());
    assert!(table_exists(&connection, "beaver_dicts").unwrap());
    assert!(!table_exists(&connection, "beaver_missing").unwrap());
    assert_eq!(wal_bytes(&source), None);

    let mut flat = Vec::new();
    flatten(
        &json!({"a": "x", "b": ["y", 2, {"c": "z"}], "d": {"e": "w"}}),
        "",
        &mut flat,
    );
    assert_eq!(
        flat,
        vec![
            ("a".to_string(), "x".to_string()),
            ("b".to_string(), "y".to_string()),
            ("b.c".to_string(), "z".to_string()),
            ("d.e".to_string(), "w".to_string()),
        ]
    );
    assert!(trigrams_of("ab").is_empty());
    assert_eq!(trigrams_of("abc").len(), 1);
    assert_eq!(trigrams_of("abcd").len(), 2);
    drop(connection);

    let report = plan_migration(&source).unwrap();
    let raw = serde_json::to_string(&report).unwrap();
    assert!(raw.contains("\"source\""));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&raw).unwrap()["dry_run"],
        true
    );
}

#[test]
fn rejects_a_legacy_column_order_that_does_not_match() {
    let (_directory, source) = fixture();
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "DROP TABLE beaver_blobs;
             CREATE TABLE beaver_blobs (
                key TEXT NOT NULL, store_name TEXT NOT NULL, data BLOB NOT NULL,
                metadata TEXT, PRIMARY KEY (store_name, key));",
        )
        .unwrap();
    drop(connection);
    let error = plan_migration(&source).unwrap_err();
    assert!(matches!(error, Error::UnsupportedSchema(_)));
    assert!(error.to_string().contains("beaver_blobs"));
    assert!(!directory.path().join("copy.db").exists());
}
