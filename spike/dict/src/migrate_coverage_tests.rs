#![cfg(unix)]

use crate::Error;
use crate::migrate::*;
use rusqlite::Connection;
use serde_json::json;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Barrier};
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
    assert_eq!(plan.documents["chunks"], 3);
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
    assert_eq!(plan.total_rows(), 2 + 1 + 3 + 3 + 3 + 5);

    let report = migrate_database(&source, &destination).unwrap();
    assert!(!report.dry_run);
    assert_eq!(report.destination.as_deref(), destination.to_str());
    assert_eq!(report.total_rows(), plan.total_rows());

    let names = tables(&destination);
    assert!(
        !names
            .iter()
            .any(|name| LEGACY_1X_TABLES.contains(&name.as_str()))
    );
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
        .query_row(
            "SELECT data FROM __beaver_sketches__ WHERE name='seen'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sketch, vec![1, 2, 3, 4]);
    let blob: Vec<u8> = connection
        .query_row(
            "SELECT data FROM __beaver_blobs__ WHERE key='k1'",
            [],
            |row| row.get(0),
        )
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
    assert_eq!(
        report.modern["other tables"]["__beaver_manager_versions__"],
        1
    );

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
    connection
        .execute_batch("CREATE TABLE app (id INTEGER)")
        .unwrap();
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
fn reserves_absent_source_sidecars_in_the_canonical_parent() {
    let (directory, source) = fixture();
    populate(&source);
    let original = fs::read(&source).unwrap();
    let child = directory.path().join("child");
    fs::create_dir(&child).unwrap();
    let alias = child.join("..");
    for (suffix, message) in [
        ("-journal", "destination is a source SQLite sidecar"),
        (
            "-mjABCDEF901",
            "destination is a source SQLite super-journal",
        ),
    ] {
        let destination = sidecar(&alias.join(source.file_name().unwrap()), suffix);
        assert!(matches!(
            migrate_database(&source, &destination),
            Err(Error::Invalid(reason)) if reason == message
        ));
        assert!(!destination.exists());
    }
    let near_match = sidecar(&alias.join(source.file_name().unwrap()), "-mjABCDEF801");
    migrate_database(&source, &near_match).unwrap();
    assert!(near_match.is_file());
    assert_eq!(fs::read(&source).unwrap(), original);
}

#[test]
fn migration_preserves_a_destination_journal_created_during_copy() {
    let (directory, source) = fixture();
    populate(&source);
    let original = fs::read(&source).unwrap();
    let destination = directory.path().join("copy.db");
    let journal = sidecar(&destination, "-journal");
    let result = migrate_database_hooked(
        &source,
        &destination,
        false,
        &MigrateCancellation::new(),
        &mut || fs::write(&journal, b"sentinel").unwrap(),
    );
    assert!(matches!(result, Err(Error::DestinationExists(_))));
    assert_eq!(fs::read(&journal).unwrap(), b"sentinel");
    assert_eq!(fs::read(&source).unwrap(), original);
    assert!(!destination.exists());
    assert!(fs::read_dir(directory.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".beaver-migrate-")
    }));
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
fn opens_a_clean_sealed_source_only_through_the_explicit_contract() {
    let (directory, source) = fixture();
    populate(&source);
    let connection = Connection::open(&source).unwrap();
    connection
        .pragma_update(None, "journal_mode", "wal")
        .unwrap();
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
    // The generic call refuses rather than inferring immutability.
    let generic = migrate_database(&source, &target);
    // The explicit contract accepts a checkpointed, writer-free file.
    let explicit = migrate_database_with(&source, &target, true, &MigrateCancellation::new());
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(directory_mode)).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(mode)).unwrap();
    assert!(matches!(
        generic.unwrap_err(),
        Error::ReadOnlyUnavailable(_) | Error::HotJournal(_)
    ));
    explicit.unwrap();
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
    let target = destination.path().join("copy.db");
    let generic = migrate_database(&sealed_source, &target);
    let explicit = migrate_database_with(&sealed_source, &target, true, &MigrateCancellation::new());
    fs::set_permissions(sealed.path(), fs::Permissions::from_mode(0o755)).unwrap();
    drop(writer);
    let generic = generic.unwrap_err();
    assert!(matches!(
        generic,
        Error::ReadOnlyUnavailable(_) | Error::HotJournal(_)
    ));
    let explicit = explicit.unwrap_err();
    assert!(matches!(explicit, Error::ReadOnlyUnavailable(_)));
    assert!(explicit.to_string().contains("-wal"));
    assert!(!target.exists());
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
        .execute(
            "DELETE FROM beaver_dicts WHERE dict_name='__metadata__'",
            [],
        )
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
    let (directory, source) = fixture();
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

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn staging_files(directory: &Path) -> Vec<PathBuf> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".beaver-migrate-"))
        })
        .collect()
}

#[test]
fn hot_journal_child() {
    let Ok(path) = std::env::var("BEAVER_TEST_HOT_JOURNAL") else {
        return;
    };
    let connection = Connection::open(&path).unwrap();
    connection
        .pragma_update(None, "journal_mode", "delete")
        .unwrap();
    connection.pragma_update(None, "cache_size", -1).unwrap();
    connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    for index in 0..5_000 {
        connection
            .execute(
                "INSERT INTO beaver_dicts VALUES ('crash', ?1, '\"uncommitted\"', NULL)",
                [format!("k{index}")],
            )
            .unwrap();
    }
    // Leave the transaction and its valid hot journal behind without running
    // SQLite's close path.
    std::process::abort();
}

#[test]
fn refuses_a_hot_rollback_journal_from_a_crashed_writer() {
    let (directory, source) = fixture();
    populate(&source);
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "migrate_coverage_tests::hot_journal_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("BEAVER_TEST_HOT_JOURNAL", &source)
        .status()
        .unwrap();
    assert!(!status.success(), "the child writer did not crash");
    let journal = sidecar(&source, "-journal");
    assert!(journal.is_file(), "no hot journal was left behind");
    let main_before = fs::read(&source).unwrap();
    let journal_before = fs::read(&journal).unwrap();
    let destination = directory.path().join("copy.db");

    let error = migrate_database(&source, &destination).unwrap_err();
    assert!(
        matches!(
            error,
            Error::HotJournal(_) | Error::ReadOnlyUnavailable(_) | Error::Sql(_)
        ),
        "{error:?}"
    );
    assert!(!destination.exists());
    assert_eq!(fs::read(&source).unwrap(), main_before);
    assert_eq!(fs::read(&journal).unwrap(), journal_before);

    let directory_mode = fs::metadata(directory.path()).unwrap().permissions().mode();
    let source_mode = fs::metadata(&source).unwrap().permissions().mode();
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o444)).unwrap();
    let error = migrate_database(&source, &destination).unwrap_err();
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(directory_mode)).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(source_mode)).unwrap();
    assert!(
        matches!(
            error,
            Error::HotJournal(_) | Error::ReadOnlyUnavailable(_) | Error::Sql(_)
        ),
        "{error:?}"
    );
    assert!(!destination.exists());
    assert_eq!(fs::read(&source).unwrap(), main_before);
    assert_eq!(fs::read(&journal).unwrap(), journal_before);
}

#[test]
fn reads_a_symlinked_source_through_its_canonical_wal() {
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
    let wal = sidecar(&source, "-wal");
    let wal_size = fs::metadata(&wal).unwrap().len();
    assert!(wal_size > 0);

    let link_directory = tempfile::tempdir().unwrap();
    let link = link_directory.path().join("link.db");
    symlink(&source, &link).unwrap();
    let link_mode = fs::metadata(link_directory.path())
        .unwrap()
        .permissions()
        .mode();
    fs::set_permissions(link_directory.path(), fs::Permissions::from_mode(0o555)).unwrap();

    let report = plan_migration(&link).unwrap();
    assert_eq!(report.wal_bytes, Some(wal_size));
    assert_eq!(report.dicts.get("late"), Some(&1));
    let destination = directory.path().join("copy.db");
    migrate_database(&link, &destination).unwrap();
    fs::set_permissions(link_directory.path(), fs::Permissions::from_mode(link_mode)).unwrap();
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
fn a_writer_opened_before_chmod_can_still_commit_visible_rows() {
    let (directory, source) = fixture();
    populate(&source);
    let writer = Connection::open(&source).unwrap();
    writer.pragma_update(None, "journal_mode", "wal").unwrap();
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    let shm = sidecar(&source, "-shm");
    {
        let reader = Connection::open_with_flags(
            &source,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM beaver_dicts", [], |row| row.get(0))
            .unwrap();
    }
    assert!(shm.is_file());
    let directory_mode = fs::metadata(directory.path()).unwrap().permissions().mode();
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o555)).unwrap();
    // The directory no longer accepts new files, but the writer's existing
    // descriptor keeps appending to the WAL. Permissions are not immutability.
    writer
        .execute(
            "INSERT INTO beaver_dicts VALUES ('late', 'after-chmod', '\"committed\"', NULL)",
            [],
        )
        .unwrap();
    let destination = tempfile::tempdir().unwrap();
    let target = destination.path().join("copy.db");
    let result = migrate_database(&source, &target);
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(directory_mode)).unwrap();
    drop(writer);
    result.unwrap();
    let connection = Connection::open(&target).unwrap();
    let value: String = connection
        .query_row(
            "SELECT value FROM __beaver_dicts__ WHERE dict_name='late'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, "\"committed\"");
}

#[test]
fn plan_child_with_constrained_tmpdir() {
    let Ok(source) = std::env::var("BEAVER_TEST_PLAN_SOURCE") else {
        return;
    };
    let report = plan_migration(&source).unwrap();
    println!("planned {} rows", report.total_rows());
}

#[test]
fn migrate_child_with_constrained_tmpdir() {
    let Ok(source) = std::env::var("BEAVER_TEST_MIGRATE_SOURCE") else {
        return;
    };
    let destination = std::env::var("BEAVER_TEST_MIGRATE_DESTINATION").unwrap();
    migrate_database(&source, &destination).unwrap();
    println!("migrated");
}

#[test]
fn plan_and_migrate_use_no_system_temporary_space() {
    let (directory, source) = fixture();
    populate(&source);
    let constrained = tempfile::tempdir().unwrap();
    let constrained_mode = fs::metadata(constrained.path())
        .unwrap()
        .permissions()
        .mode();
    fs::set_permissions(constrained.path(), fs::Permissions::from_mode(0o555)).unwrap();
    let exe = std::env::current_exe().unwrap();
    let status = Command::new(&exe)
        .args([
            "--exact",
            "migrate_coverage_tests::plan_child_with_constrained_tmpdir",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("TMPDIR", constrained.path())
        .env("BEAVER_TEST_PLAN_SOURCE", &source)
        .status()
        .unwrap();
    assert!(status.success(), "dry run needed system temporary space");
    let destination = directory.path().join("copy.db");
    let status = Command::new(&exe)
        .args([
            "--exact",
            "migrate_coverage_tests::migrate_child_with_constrained_tmpdir",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("TMPDIR", constrained.path())
        .env("BEAVER_TEST_MIGRATE_SOURCE", &source)
        .env("BEAVER_TEST_MIGRATE_DESTINATION", &destination)
        .env("BEAVER_MIGRATE_TEST_PACE_MS", "1")
        .status()
        .unwrap();
    fs::set_permissions(
        constrained.path(),
        fs::Permissions::from_mode(constrained_mode),
    )
    .unwrap();
    assert!(status.success(), "migration needed system temporary space");
    assert!(destination.is_file());
    assert_eq!(fs::read_dir(constrained.path()).unwrap().count(), 0);
}

#[test]
fn copies_multi_chunk_tables_without_loss_or_reordering() {
    let (directory, source) = fixture();
    populate(&source);
    let connection = Connection::open(&source).unwrap();
    connection.execute_batch("BEGIN").unwrap();
    for index in 0..1_237 {
        connection
            .execute(
                "INSERT INTO beaver_dicts VALUES ('bulk', ?1, ?2, NULL)",
                rusqlite::params![format!("k{index:05}"), format!("\"v{index}\"")],
            )
            .unwrap();
    }
    for index in 0..1_201 {
        connection
            .execute(
                "INSERT INTO beaver_lists VALUES ('bulk-list', ?1, ?2)",
                rusqlite::params![index as f64 + 1.0, format!("\"item-{index:05}\"")],
            )
            .unwrap();
    }
    for index in 0..701 {
        connection
            .execute(
                "INSERT INTO beaver_logs VALUES ('bulk', ?1, ?2)",
                rusqlite::params![index as f64 + 1.0, format!("{{\"n\":{index}}}")],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO beaver_blobs VALUES ('bulk', ?1, ?2, NULL)",
                rusqlite::params![format!("b{index:05}"), vec![index as u8; 3]],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO beaver_priority_queues VALUES ('bulk', ?1, ?2, ?3)",
                rusqlite::params![1.0, index as f64 + 1.0, format!("\"q{index}\"")],
            )
            .unwrap();
    }
    for index in 0..701 {
        connection
            .execute(
                "INSERT INTO beaver_collections VALUES ('bulk', ?1, ?2, ?3)",
                rusqlite::params![
                    format!("d{index:05}"),
                    vec![index as u8; 4],
                    format!("{{\"content\":\"doc {index}\"}}")
                ],
            )
            .unwrap();
    }
    connection.execute_batch("COMMIT").unwrap();
    drop(connection);

    let destination = directory.path().join("copy.db");
    let report = migrate_database(&source, &destination).unwrap();
    assert_eq!(report.dicts.get("bulk"), Some(&1_237));
    assert_eq!(report.lists.get("bulk-list"), Some(&1_201));
    assert_eq!(report.documents.get("bulk"), Some(&701));
    assert_eq!(report.vectors.get("bulk"), Some(&701));
    assert_eq!(report.copied.get("beaver_logs"), Some(&702));
    assert_eq!(report.copied.get("beaver_blobs"), Some(&702));
    assert_eq!(report.copied.get("beaver_priority_queues"), Some(&702));

    let connection = Connection::open(&destination).unwrap();
    let dicts: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM __beaver_dicts__ WHERE dict_name='bulk'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dicts, 1_237);
    let values: Vec<String> = {
        let mut statement = connection
            .prepare(
                "SELECT item_value FROM __beaver_lists__ \
                 WHERE list_name='bulk-list' ORDER BY item_order",
            )
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(values.len(), 1_201);
    assert_eq!(values.first().unwrap(), "\"item-00000\"");
    assert_eq!(values.last().unwrap(), "\"item-01200\"");
    let keys: Vec<String> = {
        let mut statement = connection
            .prepare(
                "SELECT item_order FROM __beaver_lists__ \
                 WHERE list_name='bulk-list' ORDER BY item_order",
            )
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
}

#[test]
fn cancellation_before_publish_leaves_no_destination_or_staging() {
    let (directory, source) = fixture();
    populate(&source);
    let connection = Connection::open(&source).unwrap();
    connection.execute_batch("BEGIN").unwrap();
    for index in 0..1_237 {
        connection
            .execute(
                "INSERT INTO beaver_dicts VALUES ('bulk', ?1, ?2, NULL)",
                rusqlite::params![format!("k{index:05}"), format!("\"v{index}\"")],
            )
            .unwrap();
    }
    connection.execute_batch("COMMIT").unwrap();
    drop(connection);

    let destination = directory.path().join("copy.db");
    let cancel = MigrateCancellation::new();
    let trigger = cancel.clone();
    let mut batches = 0;
    let error = migrate_database_hooked(&source, &destination, false, &cancel, &mut || {
        batches += 1;
        if batches == 2 {
            trigger.cancel();
        }
    })
    .unwrap_err();
    assert!(matches!(error, Error::Cancelled));
    assert!(batches >= 2);
    assert!(!destination.exists());
    assert!(staging_files(directory.path()).is_empty());
    assert!(!destination.with_file_name("copy.db-journal").exists());

    let already = MigrateCancellation::new();
    already.cancel();
    let error = migrate_database_with(&source, &destination, false, &already).unwrap_err();
    assert!(matches!(error, Error::Cancelled));
    assert!(!destination.exists());
}

#[test]
fn concurrent_migrations_publish_exactly_one_destination() {
    let (directory, source) = fixture();
    populate(&source);
    let destination = directory.path().join("copy.db");
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let source = source.clone();
        let destination = destination.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            migrate_database(&source, &destination)
        }));
    }
    let results: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    let successes = results.iter().filter(|result| result.is_ok()).count();
    let refused = results
        .iter()
        .filter(|result| matches!(result, Err(Error::DestinationExists(_))))
        .count();
    assert_eq!(successes, 1, "{results:?}");
    assert_eq!(refused, 3, "{results:?}");
    assert!(destination.is_file());
    assert!(staging_files(directory.path()).is_empty());
    let connection = Connection::open(&destination).unwrap();
    let check: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(check, "ok");
}

#[test]
fn refuses_alias_destinations_and_keeps_unrelated_files() {
    let (directory, source) = fixture();
    populate(&source);
    let keep = directory.path().join("keep.txt");
    fs::write(&keep, b"keep").unwrap();

    let symlinked = directory.path().join("symlink.db");
    symlink(&source, &symlinked).unwrap();
    assert!(matches!(
        migrate_database(&source, &symlinked).unwrap_err(),
        Error::DestinationExists(_)
    ));

    let dangling = directory.path().join("dangling.db");
    symlink(directory.path().join("missing"), &dangling).unwrap();
    assert!(matches!(
        migrate_database(&source, &dangling).unwrap_err(),
        Error::DestinationExists(_)
    ));

    let hard = directory.path().join("hard.db");
    fs::hard_link(&source, &hard).unwrap();
    assert!(matches!(
        migrate_database(&source, &hard).unwrap_err(),
        Error::DestinationExists(_)
    ));
    for immutable in [false, true] {
        assert!(matches!(
            plan_migration_with(&hard, immutable),
            Err(Error::AmbiguousSource(_))
        ));
    }
    fs::remove_file(hard).unwrap();

    let folder = directory.path().join("folder.db");
    fs::create_dir(&folder).unwrap();
    assert!(matches!(
        migrate_database(&source, &folder).unwrap_err(),
        Error::DestinationExists(_)
    ));

    assert!(matches!(
        migrate_database(&source, &source).unwrap_err(),
        Error::DestinationExists(_)
    ));
    assert_eq!(fs::read(&keep).unwrap(), b"keep");

    let destination = directory.path().join("copy.db");
    migrate_database(&source, &destination).unwrap();
    let mode = fs::metadata(&destination).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o666 & !current_umask());
    assert_eq!(fs::read(&keep).unwrap(), b"keep");
}

#[test]
fn a_mid_copy_type_error_leaves_no_destination_or_staging() {
    let (directory, source) = fixture();
    populate(&source);
    let connection = Connection::open(&source).unwrap();
    connection
        .execute(
            "INSERT INTO beaver_dicts VALUES ('bad', 'blob-value', x'00ff', NULL)",
            [],
        )
        .unwrap();
    drop(connection);
    let destination = directory.path().join("copy.db");
    let error = migrate_database(&source, &destination).unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error:?}");
    assert!(!destination.exists());
    assert!(staging_files(directory.path()).is_empty());
}

#[test]
fn refuses_a_partial_legacy_archive_without_its_anchor_tables() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("partial.db");
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE beaver_logs (
                log_name TEXT NOT NULL, timestamp REAL NOT NULL, data TEXT NOT NULL,
                PRIMARY KEY (log_name, timestamp));",
        )
        .unwrap();
    drop(connection);
    let error = plan_migration(&source).unwrap_err();
    assert!(matches!(error, Error::UnsupportedSchema(_)));
    assert!(error.to_string().contains("missing beaver_dicts"));
    assert!(!directory.path().join("copy.db").exists());
}

#[test]
fn refuses_an_unreadable_wal() {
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
    let wal = sidecar(&source, "-wal");
    let mode = fs::metadata(&wal).unwrap().permissions().mode();
    fs::set_permissions(&wal, fs::Permissions::from_mode(0o000)).unwrap();
    let destination = directory.path().join("copy.db");
    let error = migrate_database(&source, &destination);
    fs::set_permissions(&wal, fs::Permissions::from_mode(mode)).unwrap();
    drop(writer);
    let error = error.unwrap_err();
    assert!(
        matches!(
            error,
            Error::ReadOnlyUnavailable(_) | Error::HotJournal(_) | Error::Io(_) | Error::Sql(_)
        ),
        "{error:?}"
    );
    assert!(!destination.exists());
}

#[test]
fn reports_a_published_destination_when_directory_sync_fails() {
    let (_directory, source) = fixture();
    populate(&source);
    let output = tempfile::tempdir().unwrap();
    let destination = output.path().join("copy.db");
    let mode = fs::metadata(output.path()).unwrap().permissions().mode();
    // Write and execute without read: the link can be created, but opening the
    // directory for fsync fails.
    fs::set_permissions(output.path(), fs::Permissions::from_mode(0o333)).unwrap();
    let error = migrate_database(&source, &destination);
    fs::set_permissions(output.path(), fs::Permissions::from_mode(mode)).unwrap();
    let error = error.unwrap_err();
    assert!(matches!(error, Error::PublishedNotDurable(_)), "{error:?}");
    assert!(destination.is_file());
    assert!(error.to_string().contains("published and is complete"));
}

#[test]
fn the_explicit_immutable_contract_refuses_a_hot_journal() {
    let (directory, source) = fixture();
    populate(&source);
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "migrate_coverage_tests::hot_journal_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("BEAVER_TEST_HOT_JOURNAL", &source)
        .status()
        .unwrap();
    assert!(!status.success());
    let destination = directory.path().join("copy.db");
    let error =
        migrate_database_with(&source, &destination, true, &MigrateCancellation::new()).unwrap_err();
    assert!(matches!(error, Error::HotJournal(_)), "{error:?}");
    assert!(!destination.exists());
}

#[test]
fn refuses_empty_paths() {
    let (directory, source) = fixture();
    assert!(matches!(plan_migration("").unwrap_err(), Error::Invalid(_)));
    assert!(matches!(
        migrate_database(&source, "").unwrap_err(),
        Error::Invalid(_)
    ));
    assert!(!directory.path().join("copy.db").exists());
}

#[test]
fn reports_a_split_brain_with_a_foreign_modern_table_shape() {
    let (_directory, source) = fixture();
    populate(&source);
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE __beaver_dicts__ (unexpected TEXT NOT NULL);
             INSERT INTO __beaver_dicts__ VALUES ('x');
             CREATE TABLE __beaver_unknown__ (value TEXT NOT NULL);
             INSERT INTO __beaver_unknown__ VALUES ('y');",
        )
        .unwrap();
    drop(connection);
    let report = plan_migration(&source).unwrap();
    assert!(report.split_brain);
    assert_eq!(report.modern["other tables"]["__beaver_unknown__"], 1);
}

#[test]
fn migrates_a_source_without_a_trigram_table() {
    let (directory, source) = fixture();
    populate(&source);
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch("DROP TABLE beaver_trigrams")
        .unwrap();
    drop(connection);
    let destination = directory.path().join("copy.db");
    migrate_database(&source, &destination).unwrap();
    let connection = Connection::open(&destination).unwrap();
    let trigrams: i64 = connection
        .query_row("SELECT COUNT(*) FROM __beaver_trigrams__", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(trigrams, 0);
}

#[test]
fn compact_list_keys_are_short_ordered_and_insertable() {
    use crate::fracdex::between;
    use crate::migrate::list_keys::{CompactKeys, width};

    assert_eq!(width(0), 0);
    assert_eq!(width(1), 2);
    assert_eq!(width(1_798), 2);
    assert_eq!(width(1_799), 3);
    assert_eq!(width(111_476), 3);
    assert_eq!(width(111_477), 4);

    assert_eq!(CompactKeys::new(0).count(), 0);
    assert_eq!(CompactKeys::new(3).collect::<Vec<_>>(), ["21", "23", "25"]);
    assert_eq!(CompactKeys::new(30_000).next().as_deref(), Some("201"));

    for count in [1, 2, 61, 62, 1_798, 1_799, 5_001, 30_000] {
        let keys: Vec<String> = CompactKeys::new(count).collect();
        assert_eq!(keys.len(), count as usize);
        let width = width(count);
        assert!(keys.iter().all(|key| key.len() == width), "{count}");
        assert!(keys.windows(2).all(|pair| pair[0] < pair[1]), "{count}");
        assert!(keys[0].as_bytes()[0] >= b'2', "{count}");
        assert!(
            keys.iter().all(|key| key.as_bytes()[width - 1] != b'0'),
            "{count}"
        );
        let predecessor = between(None, Some(keys[0].as_str())).unwrap();
        assert!(predecessor < keys[0], "{count}");
        let successor = between(keys.last().map(String::as_str), None).unwrap();
        assert!(
            successor.as_str() > keys.last().unwrap().as_str(),
            "{count}"
        );
        for pair in keys.windows(2) {
            let middle = between(Some(pair[0].as_str()), Some(pair[1].as_str())).unwrap();
            assert!(pair[0] < middle && middle < pair[1], "{count}: {pair:?}");
        }
        assert_eq!(
            keys.iter().map(String::len).sum::<usize>(),
            count as usize * width
        );
    }
}

#[tokio::test]
async fn real_list_recovery_pins_a_snapshot_and_never_publishes_invalid_rows() {
    // v2.0rc3: beaver/core.py, CREATE TABLE __beaver_lists__.
    const RELEASED_REAL: &str = "CREATE TABLE __beaver_lists__ (
        list_name TEXT NOT NULL, item_order REAL NOT NULL, item_value TEXT NOT NULL,
        PRIMARY KEY (list_name, item_order));";
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("rc3.db");
    let destination = dir.path().join("recovered.db");
    let writer = Connection::open(&source).unwrap();
    writer.execute_batch(RELEASED_REAL).unwrap();
    writer.execute_batch("PRAGMA journal_mode=WAL;
        CREATE TABLE application(id INTEGER PRIMARY KEY, label TEXT);
        INSERT INTO application VALUES (1, 'snapshot');").unwrap();
    assert_eq!(crate::recover_real_lists(&source, &destination).unwrap(), 0);
    std::fs::remove_file(&destination).unwrap();

    writer.execute_batch("INSERT INTO __beaver_lists__ VALUES
        ('a', 1.5, '2'), ('b', -1.5, '3'), ('a', -1.5, '1');").unwrap();
    let before = std::fs::read(&source).unwrap();
    let cancel = crate::MigrateCancellation::default();
    let recovered = crate::migrate::recover_real_lists_hooked(&source, &destination, &cancel, || {
        writer.execute_batch("INSERT INTO __beaver_lists__ VALUES ('a', 2, '4');
                              UPDATE application SET label='later'").unwrap();
    }).unwrap();
    assert_eq!(recovered, 3);
    assert_eq!(std::fs::read(&source).unwrap(), before);
    let copy = Connection::open(&destination).unwrap();
    let label: String = copy.query_row("SELECT label FROM application", [], |row| row.get(0)).unwrap();
    assert_eq!(label, "snapshot");
    let db = crate::Database::open(destination.to_str().unwrap().into()).await.unwrap();
    assert_eq!(db.list("a").get(0).await.unwrap(), serde_json::json!(1));
    assert_eq!(db.list("a").get(1).await.unwrap(), serde_json::json!(2));
    assert_eq!(db.list("a").count().await.unwrap(), 2);

    let raced = dir.path().join("raced.db");
    let error = crate::migrate::recover_real_lists_hooked(&source, &raced, &cancel, || {
        std::fs::write(&raced, b"other writer").unwrap();
    })
    .unwrap_err();
    assert!(matches!(error, crate::Error::DestinationExists(_)));
    assert_eq!(std::fs::read(&raced).unwrap(), b"other writer");

    let dependent = dir.path().join("dependent.db");
    writer
        .execute_batch("CREATE VIEW list_view AS SELECT * FROM __beaver_lists__")
        .unwrap();
    let error = crate::recover_real_lists(&source, &dependent).unwrap_err();
    assert!(matches!(error, crate::Error::UnsupportedSchema(_)));
    assert!(error.to_string().contains("depends on the list table"));
    assert!(!dependent.exists());
    writer.execute_batch("DROP VIEW list_view").unwrap();

    let invalid = dir.path().join("invalid.db");
    writer.execute("INSERT INTO __beaver_lists__ VALUES ('z', 1, 'invalid JSON')", []).unwrap();
    let error = crate::recover_real_lists(&source, &invalid).unwrap_err();
    assert!(matches!(error, crate::Error::UnsupportedSchema(_)));
    assert!(error.to_string().contains("invalid list JSON"));
    assert!(!invalid.exists());
    assert!(!std::fs::read_dir(dir.path()).unwrap().any(|entry| {
        entry.unwrap().file_name().to_string_lossy().starts_with(".beaver-migrate-")
    }));
}
