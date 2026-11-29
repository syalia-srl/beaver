use beaver_dict::{Database, Error, Format, LoadStrategy};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{io::Cursor, path::Path, time::Duration};
use tempfile::tempdir;

const LIMIT: Duration = Duration::from_secs(10);

async fn open(path: &Path) -> Database {
    Database::open_with_timeout(path.to_str().unwrap().into(), LIMIT)
        .await
        .unwrap()
}

#[tokio::test]
async fn store_round_trip_and_identity() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("blobs.db");
    let db = open(&path).await;
    assert!(matches!(db.blob(""), Err(Error::Invalid(_))));

    let store = db.blob("files").unwrap();
    assert_eq!(store.count().await.unwrap(), 0);
    assert!(!store.contains("a").await.unwrap());
    assert!(matches!(store.get("a").await, Err(Error::Missing(_))));
    assert!(matches!(store.fetch_raw("a").await, Err(Error::Missing(_))));
    assert!(matches!(store.delete("a").await, Err(Error::Missing(_))));

    store
        .put_raw(
            "a".into(),
            vec![0, 255, 1],
            Some(r#"{"kind":"raw"}"#.into()),
        )
        .await
        .unwrap();
    store.put_raw("b".into(), Vec::new(), None).await.unwrap();
    store.set_raw("c".into(), b"text".to_vec()).await.unwrap();
    store.put_raw("a".into(), vec![9], None).await.unwrap();

    assert_eq!(store.count().await.unwrap(), 3);
    assert!(store.contains("a").await.unwrap());
    assert_eq!(store.get("a").await.unwrap(), vec![9]);
    let item = store.fetch_raw("c").await.unwrap();
    assert_eq!(item.key, "c");
    assert_eq!(item.data, b"text");
    assert_eq!(item.metadata, None);
    assert_eq!(store.keys().await.unwrap(), ["b", "c", "a"]);
    assert_eq!(
        store.items().await.unwrap(),
        [
            ("b".into(), Vec::new()),
            ("c".into(), b"text".to_vec()),
            ("a".into(), vec![9]),
        ]
    );

    store.delete("b").await.unwrap();
    assert_eq!(store.keys().await.unwrap(), ["c", "a"]);
    store.clear().await.unwrap();
    assert_eq!(store.count().await.unwrap(), 0);
    assert!(store.keys().await.unwrap().is_empty());

    // A store is a namespace: another name sees nothing.
    db.blob("other")
        .unwrap()
        .put_raw("a".into(), vec![1], None)
        .await
        .unwrap();
    assert!(!store.contains("a").await.unwrap());
}

#[tokio::test]
async fn dumps_carry_metadata_and_payload_only_on_request() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("dump.db")).await;
    let store = db.blob("files").unwrap();
    store
        .put_raw(
            "a".into(),
            b"binary\x00\xff".to_vec(),
            Some(r#"{"kind":"raw","n":1}"#.into()),
        )
        .await
        .unwrap();
    store
        .put_raw("b".into(), b"plain".to_vec(), None)
        .await
        .unwrap();

    let jsonl = store
        .dump(Format::JsonLines, false, Vec::new())
        .await
        .unwrap();
    let lines: Vec<Value> = String::from_utf8(jsonl)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["key"], "a");
    assert_eq!(lines[0]["metadata"], json!({"kind": "raw", "n": 1}));
    assert_eq!(lines[0]["size"], 8);
    assert!(lines[0]["payload"].is_string());

    let json = store.dump(Format::Json, false, Vec::new()).await.unwrap();
    let document: Value = serde_json::from_slice(&json).unwrap();
    assert_eq!(document["metadata"]["type"], "BlobStore");
    assert_eq!(document["metadata"]["name"], "files");
    assert_eq!(document["metadata"]["count"], 2);
    assert!(document["items"][0]["payload"].is_null());
    assert!(document["items"][1]["metadata"].is_null());

    let carried = store.dump(Format::Json, true, Vec::new()).await.unwrap();
    let document: Value = serde_json::from_slice(&carried).unwrap();
    assert_eq!(document["items"][0]["payload"], "YmluYXJ5AP8=");
}

#[tokio::test]
async fn loads_apply_atomically_in_both_formats() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("load.db")).await;
    let source = db.blob("source").unwrap();
    source
        .put_raw("a".into(), b"one".to_vec(), Some(r#"{"n":1}"#.into()))
        .await
        .unwrap();
    source
        .put_raw("b".into(), b"two".to_vec(), None)
        .await
        .unwrap();

    let destination = db.blob("destination").unwrap();
    destination
        .put_raw("keep".into(), b"old".to_vec(), None)
        .await
        .unwrap();
    for format in [Format::Json, Format::JsonLines] {
        let dump = source.dump(format, true, Vec::new()).await.unwrap();
        destination
            .load(format, LoadStrategy::Overwrite, Cursor::new(dump.clone()))
            .await
            .unwrap();
        assert_eq!(destination.keys().await.unwrap(), ["a", "b"]);
        assert_eq!(destination.get("a").await.unwrap(), b"one");
        assert_eq!(
            destination
                .fetch_raw("a")
                .await
                .unwrap()
                .metadata
                .as_deref(),
            Some(r#"{"n":1}"#)
        );

        destination
            .load(format, LoadStrategy::Append, Cursor::new(dump))
            .await
            .unwrap();
        assert_eq!(destination.count().await.unwrap(), 2);
    }

    let control = destination.snapshot_raw().await.unwrap();
    let broken = br#"{"metadata":{"type":"BlobStore"},"items":[
        {"key":"a","payload":"b25l"},
        {"key":"b","payload":null}
    ]}"#;
    assert!(matches!(
        destination
            .load(
                Format::Json,
                LoadStrategy::Overwrite,
                Cursor::new(broken.to_vec())
            )
            .await,
        Err(Error::Invalid(_))
    ));
    // The whole document is decoded before the writer opens, so nothing moved.
    assert_eq!(destination.snapshot_raw().await.unwrap(), control);

    let not_base64 = br#"{"items":[{"key":"a","payload":"***"}]}"#;
    assert!(matches!(
        destination
            .load(
                Format::Json,
                LoadStrategy::Overwrite,
                Cursor::new(not_base64.to_vec())
            )
            .await,
        Err(Error::Invalid(_))
    ));
    assert_eq!(destination.snapshot_raw().await.unwrap(), control);

    let bad: [&[u8]; 3] = [
        b"[]",
        br#"{"items":{}}"#,
        br#"{"items":[{"payload":"b25l"}]}"#,
    ];
    for bad in bad {
        assert!(
            destination
                .load(
                    Format::Json,
                    LoadStrategy::Overwrite,
                    Cursor::new(bad.to_vec())
                )
                .await
                .is_err(),
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
    assert_eq!(destination.snapshot_raw().await.unwrap(), control);

    let empty = destination
        .load(
            Format::JsonLines,
            LoadStrategy::Append,
            Cursor::new(b"\n \n".to_vec()),
        )
        .await;
    assert!(empty.is_ok());
    // A dump without an items array imports nothing, as in 2.5.
    destination
        .load(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(b"{}".to_vec()),
        )
        .await
        .unwrap();
    assert_eq!(destination.count().await.unwrap(), 0);
}

#[tokio::test]
async fn writes_join_the_caller_transaction() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("tx.db")).await;
    let store = db.blob("files").unwrap();

    let tx = db.transaction().await.unwrap();
    tx.blob("files")
        .unwrap()
        .put_raw("a".into(), vec![1], None)
        .await
        .unwrap();
    tx.finish(false).await.unwrap();
    assert_eq!(store.count().await.unwrap(), 0);

    let tx = db.transaction().await.unwrap();
    tx.blob("files")
        .unwrap()
        .put_raw("a".into(), vec![1], None)
        .await
        .unwrap();
    tx.finish(true).await.unwrap();
    assert_eq!(store.get("a").await.unwrap(), vec![1]);

    {
        let tx = db.transaction().await.unwrap();
        tx.blob("files").unwrap().delete("a").await.unwrap();
    }
    assert_eq!(store.count().await.unwrap(), 1);
}

#[tokio::test]
async fn the_released_file_is_read_and_written_faithfully() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("released.db");
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "CREATE TABLE __beaver_blobs__(
            store_name TEXT NOT NULL, key TEXT NOT NULL,
            data BLOB NOT NULL, metadata TEXT,
            PRIMARY KEY (store_name, key));
         INSERT INTO __beaver_blobs__ VALUES
            ('files', 'a', X'00FF', '{\"n\": 2}'),
            ('files', 'b', X'', NULL),
            ('other', 'a', X'01', NULL);
         PRAGMA user_version = 1;",
    )
    .unwrap();
    drop(raw);

    let db = open(&path).await;
    let store = db.blob("files").unwrap();
    assert_eq!(store.keys().await.unwrap(), ["a", "b"]);
    assert_eq!(store.get("a").await.unwrap(), vec![0, 255]);
    assert_eq!(
        store.fetch_raw("a").await.unwrap().metadata.as_deref(),
        Some(r#"{"n": 2}"#)
    );
    store
        .put_raw("c".into(), b"new".to_vec(), None)
        .await
        .unwrap();

    let raw = Connection::open(&path).unwrap();
    let rows: i64 = raw
        .query_row("SELECT count(*) FROM __beaver_blobs__", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 4);
    let metadata: String = raw
        .query_row(
            "SELECT metadata FROM __beaver_blobs__ WHERE key='a' AND store_name='files'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(metadata, r#"{"n": 2}"#);
}

#[tokio::test]
async fn a_foreign_schema_is_reported_not_used() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("foreign.db");
    let db = open(&path).await;
    db.blob("files")
        .unwrap()
        .put_raw("a".into(), vec![1], None)
        .await
        .unwrap();
    drop(db);

    let raw = Connection::open(&path).unwrap();
    for sql in [
        "DROP TABLE __beaver_blobs__;
         CREATE TABLE __beaver_blobs__(
            store_name TEXT NOT NULL, key TEXT NOT NULL,
            data TEXT NOT NULL, metadata TEXT,
            PRIMARY KEY (store_name, key))",
        "DROP TABLE __beaver_blobs__;
         CREATE TABLE __beaver_blobs__(
            store_name TEXT NOT NULL, key TEXT NOT NULL,
            data BLOB, metadata TEXT,
            PRIMARY KEY (store_name, key))",
        "DROP TABLE __beaver_blobs__;
         CREATE TABLE __beaver_blobs__(store_name TEXT, key TEXT, data BLOB, metadata TEXT)",
        "DROP TABLE __beaver_blobs__;
         CREATE TABLE __beaver_blobs__(
            store_name TEXT NOT NULL, key TEXT NOT NULL,
            data BLOB NOT NULL, metadata TEXT,
            PRIMARY KEY (store_name, key));
         CREATE TRIGGER guard AFTER INSERT ON __beaver_blobs__
         BEGIN SELECT 1; END",
        "DROP TABLE __beaver_blobs__;
         CREATE VIEW __beaver_blobs__ AS SELECT 'a' AS store_name",
    ] {
        raw.execute_batch(sql).unwrap();
        assert!(
            matches!(
                Database::open(path.to_str().unwrap().into()).await,
                Err(Error::UnsupportedSchema(_))
            ),
            "{sql}"
        );
    }
}

#[tokio::test]
async fn arbitrary_bytes_survive_the_file() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("bytes.db");
    let db = open(&path).await;
    let store = db.blob("files").unwrap();
    let payload: Vec<u8> = (0..=255u8).cycle().take(1 << 20).collect();
    store
        .put_raw("big".into(), payload.clone(), None)
        .await
        .unwrap();
    store.put_raw("".into(), vec![0], None).await.unwrap();
    drop(db);

    let db = open(&path).await;
    let store = db.blob("files").unwrap();
    assert_eq!(store.get("big").await.unwrap(), payload);
    assert_eq!(store.get("").await.unwrap(), vec![0]);
}

#[tokio::test]
async fn a_missing_blob_table_is_created_on_the_next_open() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("repair.db");
    let db = open(&path).await;
    db.blob("files")
        .unwrap()
        .put_raw("a".into(), vec![1], None)
        .await
        .unwrap();
    drop(db);

    let raw = Connection::open(&path).unwrap();
    raw.execute_batch("DROP TABLE __beaver_blobs__").unwrap();
    drop(raw);

    let db = open(&path).await;
    let store = db.blob("files").unwrap();
    assert_eq!(store.count().await.unwrap(), 0);
    store.put_raw("b".into(), vec![2], None).await.unwrap();
    assert_eq!(store.get("b").await.unwrap(), vec![2]);
}
