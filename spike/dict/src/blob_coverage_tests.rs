//! Fault-injection tests for blob paths that public calls cannot reach.

use super::{decode, entry, read_items};
use crate::{Database, Error, Format, LoadStrategy, blob_schema};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde_json::json;
use std::{
    io::{BufRead, Cursor},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

async fn database() -> Database {
    Database::open(":memory:".into()).await.unwrap()
}

fn deny_blobs(context: AuthContext<'_>) -> Authorization {
    match context.action {
        AuthAction::Read { table_name, .. } if table_name == "__beaver_blobs__" => {
            Authorization::Deny
        }
        AuthAction::Delete { table_name } if table_name == "__beaver_blobs__" => {
            Authorization::Deny
        }
        AuthAction::Insert { table_name } if table_name == "__beaver_blobs__" => {
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }
}

#[tokio::test]
async fn rejected_inserts_and_deletes_are_reported() {
    let db = database().await;
    let store = db.blob("files").unwrap();
    db.connection
        .lock()
        .await
        .execute_batch(
            "CREATE TRIGGER ignore_insert BEFORE INSERT ON __beaver_blobs__
             BEGIN SELECT RAISE(IGNORE); END",
        )
        .unwrap();
    let error = store.put_raw("a".into(), vec![1], None).await.unwrap_err();
    assert!(matches!(error, Error::Invalid(_)), "{error}");
    db.connection
        .lock()
        .await
        .execute_batch("DROP TRIGGER ignore_insert")
        .unwrap();

    store.put_raw("a".into(), vec![1], None).await.unwrap();
    db.connection
        .lock()
        .await
        .execute_batch(
            "CREATE TRIGGER ignore_delete BEFORE DELETE ON __beaver_blobs__
             BEGIN SELECT RAISE(IGNORE); END",
        )
        .unwrap();
    let error = store.clear().await.unwrap_err();
    assert!(matches!(error, Error::Invalid(_)), "{error}");
}

#[tokio::test]
async fn delete_and_dump_report_denied_statements() {
    let db = database().await;
    let store = db.blob("files").unwrap();
    store.put_raw("a".into(), vec![1], None).await.unwrap();
    db.connection
        .lock()
        .await
        .authorizer(Some(deny_blobs as fn(AuthContext<'_>) -> Authorization))
        .unwrap();
    let error = store.delete("a").await.unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
    let error = store.clear().await.unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
    let error = store
        .dump(Format::Json, true, Vec::new())
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
    let error = store
        .dump(Format::JsonLines, true, Vec::new())
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
    db.connection
        .lock()
        .await
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    assert_eq!(store.get("a").await.unwrap(), vec![1]);
}

#[tokio::test]
async fn read_errors_surface_from_every_query() {
    let db = database().await;
    let store = db.blob("files").unwrap();
    store.put_raw("a".into(), vec![1], None).await.unwrap();
    db.connection
        .lock()
        .await
        .authorizer(Some(deny_blobs as fn(AuthContext<'_>) -> Authorization))
        .unwrap();
    let error = store.count().await.unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
    assert!(store.keys().await.is_err());
    assert!(store.items().await.is_err());
    assert!(store.snapshot_raw().await.is_err());
    assert!(store.contains("a").await.is_err());
    db.connection
        .lock()
        .await
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
}

#[tokio::test]
async fn dumps_report_sink_and_metadata_failures() {
    #[derive(Debug)]
    struct FailAfter(usize);
    impl std::io::Write for FailAfter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.0 == 0 {
                return Err(std::io::Error::other("sink closed"));
            }
            let taken = bytes.len().min(self.0);
            self.0 -= taken;
            Ok(taken)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let db = database().await;
    let store = db.blob("files").unwrap();
    store.put_raw("a".into(), vec![1], None).await.unwrap();
    let budget = b"{\"metadata\":".len();
    let error = store
        .dump(Format::Json, true, FailAfter(budget))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Json(_) | Error::Io(_)), "{error}");

    // Fail exactly when the first item starts, inside the item serializer.
    let full = store.dump(Format::Json, true, Vec::new()).await.unwrap();
    let marker = b"\"items\":[";
    let start = full
        .windows(marker.len())
        .position(|window| window == marker)
        .unwrap()
        + marker.len();
    let error = store
        .dump(Format::Json, true, FailAfter(start))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Json(_) | Error::Io(_)), "{error}");

    db.connection
        .lock()
        .await
        .execute(
            "UPDATE __beaver_blobs__ SET metadata='not json' WHERE key='a'",
            [],
        )
        .unwrap();
    let error = store
        .dump(Format::Json, true, Vec::new())
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Json(_)), "{error}");
}

#[tokio::test]
async fn a_failing_reader_stops_the_load() {
    struct Broken;
    impl std::io::Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("disk gone"))
        }
    }
    impl BufRead for Broken {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            Err(std::io::Error::other("disk gone"))
        }
        fn consume(&mut self, _: usize) {}
    }

    let db = database().await;
    let store = db.blob("files").unwrap();
    let error = store
        .load(Format::Json, LoadStrategy::Overwrite, Broken)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Io(_)), "{error}");
    let error = store
        .load(Format::JsonLines, LoadStrategy::Overwrite, Broken)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Io(_)), "{error}");
}

#[test]
fn entries_are_validated_before_decoding() {
    let error = entry(&json!([])).unwrap_err();
    assert!(error.to_string().contains("object"), "{error}");

    let error = entry(&json!({"payload": "QQ=="})).unwrap_err();
    assert!(error.to_string().contains("string key"), "{error}");

    let error = entry(&json!({"key": 1, "payload": "QQ=="})).unwrap_err();
    assert!(error.to_string().contains("string key"), "{error}");

    let error = entry(&json!({"key": "a", "payload": 1})).unwrap_err();
    assert!(error.to_string().contains("must be a string"), "{error}");

    let error = decode(entry(&json!({"key": "a", "payload": "***"})).unwrap()).unwrap_err();
    assert!(error.to_string().contains("base64"), "{error}");

    let error = decode(super::Entry {
        key: "a".into(),
        payload: None,
        metadata: None,
    })
    .unwrap_err();
    assert!(error.to_string().contains("no payload"), "{error}");

    let (key, data, metadata) = entry(&json!({
        "key": "a", "payload": "QQ==", "metadata": [1, {"n": null}],
    }))
    .and_then(decode)
    .unwrap();
    assert_eq!(
        (key.as_str(), data, metadata.as_deref()),
        ("a", vec![b'A'], Some(r#"[1,{"n":null}]"#))
    );

    let (_, _, metadata) = decode(super::Entry {
        key: "a".into(),
        payload: Some("QQ==".into()),
        metadata: None,
    })
    .unwrap();
    assert_eq!(metadata, None);
}

#[test]
fn a_cancelled_reader_checks_the_flag_on_every_record() {
    let flag = AtomicBool::new(true);
    let document = br#"{"items":[{"key":"a","payload":"QQ=="}]}"#;
    let error = read_items(Format::Json, Cursor::new(document.to_vec()), &flag, |_| {
        Ok(())
    })
    .unwrap_err();
    assert!(matches!(error, Error::Cancelled));

    let flag = AtomicBool::new(true);
    let document = b"{\"key\":\"a\",\"payload\":\"QQ==\"}\n";
    let error = read_items(
        Format::JsonLines,
        Cursor::new(document.to_vec()),
        &flag,
        |_| Ok(()),
    )
    .unwrap_err();
    assert!(matches!(error, Error::Cancelled));
}

#[test]
fn schema_read_only_missing_table_and_creation_failure() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let writable = Connection::open(file.path()).unwrap();
    writable
        .execute_batch("CREATE TABLE marker (value)")
        .unwrap();
    drop(writable);
    let reader =
        Connection::open_with_flags(file.path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert!(!blob_schema::initialize(&reader, false).unwrap());
    assert!(matches!(
        blob_schema::initialize(&reader, true),
        Err(Error::Sql(rusqlite::Error::SqliteFailure(error, _)))
            if error.code == ErrorCode::ReadOnly
    ));
    let writable = Connection::open(file.path()).unwrap();
    assert!(blob_schema::initialize(&writable, true).unwrap());
}

#[test]
fn schema_column_check_propagates_function_error() {
    let connection = Connection::open_in_memory().unwrap();
    assert!(blob_schema::initialize(&connection, true).unwrap());
    connection
        .create_scalar_function(
            "upper",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            |_| -> rusqlite::Result<String> {
                Err(rusqlite::Error::UserFunctionError(
                    "column check failed".into(),
                ))
            },
        )
        .unwrap();
    let error = blob_schema::initialize(&connection, false).unwrap_err();
    assert!(matches!(error, Error::Sql(_)));
    assert!(error.to_string().contains("column check failed"));
}

#[test]
fn schema_index_lookup_propagates_authorization_error() {
    let mut connection = Connection::open_in_memory().unwrap();
    assert!(blob_schema::initialize(&connection, true).unwrap());
    let columns_checked = Arc::new(AtomicBool::new(false));
    let denied = columns_checked.clone();
    connection
        .authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Pragma {
                pragma_name: "table_xinfo",
                ..
            } => {
                columns_checked.store(true, Ordering::Relaxed);
                Authorization::Allow
            }
            AuthAction::Read { table_name, .. }
                if matches!(table_name, "sqlite_master" | "sqlite_schema")
                    && denied.load(Ordering::Relaxed) =>
            {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }))
        .unwrap();
    let error = blob_schema::initialize(&connection, false).unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
}

#[test]
fn schema_rejects_a_primary_key_out_of_order() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE __beaver_blobs__(
                store_name TEXT NOT NULL, key TEXT NOT NULL,
                data BLOB NOT NULL, metadata TEXT,
                PRIMARY KEY (store_name, key DESC))",
        )
        .unwrap();
    let error = blob_schema::initialize(&connection, false).unwrap_err();
    assert!(error.to_string().contains("primary key"), "{error}");
}

#[test]
fn schema_index_check_propagates_authorizer_error() {
    let mut connection = Connection::open_in_memory().unwrap();
    assert!(blob_schema::initialize(&connection, true).unwrap());
    connection
        .authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Pragma {
                pragma_name: "index_list",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    let error = blob_schema::initialize(&connection, false).unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
}
