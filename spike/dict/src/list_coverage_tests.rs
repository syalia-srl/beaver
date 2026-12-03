use super::{Database, Error, Format, fracdex, list_schema, operation};
use rusqlite::functions::FunctionFlags;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[test]
fn list_schema_creation_propagates_read_only_error() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let writable = Connection::open(file.path()).unwrap();
    writable
        .execute_batch("CREATE TABLE marker (value)")
        .unwrap();
    let reader =
        Connection::open_with_flags(file.path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert!(!list_schema::initialize(&reader, false).unwrap());
    assert!(matches!(
        list_schema::initialize(&reader, true),
        Err(Error::Sql(rusqlite::Error::SqliteFailure(error, _)))
            if error.code == ErrorCode::ReadOnly
    ));
}

#[test]
fn list_schema_propagates_introspection_errors() {
    let connection = Connection::open_in_memory().unwrap();
    assert!(list_schema::initialize(&connection, true).unwrap());

    // The preliminary item_order lookup does not call upper() for the other
    // columns. Failing on the second invocation reaches the full column check.
    let upper_calls = AtomicUsize::new(0);
    connection
        .create_scalar_function("upper", 1, FunctionFlags::SQLITE_UTF8, move |context| {
            if upper_calls.fetch_add(1, Ordering::Relaxed) == 0 {
                Ok(context.get::<String>(0)?.to_ascii_uppercase())
            } else {
                Err(rusqlite::Error::UserFunctionError(
                    "column check failed".into(),
                ))
            }
        })
        .unwrap();
    let error = list_schema::initialize(&connection, false).unwrap_err();
    assert!(matches!(error, Error::Sql(_)));
    assert!(error.to_string().contains("column check failed"));
    connection
        .create_scalar_function("upper", 1, FunctionFlags::SQLITE_UTF8, |_| {
            Err::<String, _>(rusqlite::Error::UserFunctionError("order check failed".into()))
        })
        .unwrap();
    let error = list_schema::initialize(&connection, false).unwrap_err();
    assert!(error.to_string().contains("order check failed"));
}

#[test]
fn list_schema_propagates_authorizer_errors() {
    for denied in ["index_list", "table_list"] {
        let mut connection = Connection::open_in_memory().unwrap();
        assert!(list_schema::initialize(&connection, true).unwrap());
        let denied_pragma = Arc::new(AtomicBool::new(false));
        let observed = denied_pragma.clone();
        connection
            .authorizer(Some(move |context: AuthContext<'_>| match context.action {
                AuthAction::Pragma { pragma_name, .. } if pragma_name == denied => {
                    observed.store(true, Ordering::Relaxed);
                    Authorization::Deny
                }
                _ => Authorization::Allow,
            }))
            .unwrap();
        let error = list_schema::initialize(&connection, false).unwrap_err();
        assert!(matches!(error, Error::Sql(_)));
        assert!(denied_pragma.load(Ordering::Relaxed), "{denied}: {error}");
        connection
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .unwrap();
        assert!(list_schema::initialize(&connection, false).unwrap());
    }
}

#[tokio::test]
async fn list_json_dump_propagates_sqlite_clock_error() {
    let database = Database::open(":memory:".into()).await.unwrap();
    let list = database.list("clock");
    list.push(json!(1)).await.unwrap();
    database
        .connection
        .lock()
        .await
        .create_scalar_function("strftime", 2, FunctionFlags::SQLITE_UTF8, |_| {
            Err::<String, _>(rusqlite::Error::UserFunctionError("clock failed".into()))
        })
        .unwrap();

    let error = list.dump(Format::Json, Vec::new()).await.unwrap_err();
    assert!(matches!(error, Error::Sql(_)));
    assert!(error.to_string().contains("clock failed"));
    assert_eq!(list.count().await.unwrap(), 1);
}

#[test]
fn rollback_journal_reader_cannot_promote_past_reserved_writer() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let reader = Connection::open(file.path()).unwrap();
    let writer = Connection::open(file.path()).unwrap();
    reader
        .execute_batch(
            "PRAGMA journal_mode=DELETE;
             CREATE TABLE __beaver_dicts__ (value);
             BEGIN;
             SELECT count(*) FROM __beaver_dicts__;",
        )
        .unwrap();
    reader.busy_timeout(std::time::Duration::ZERO).unwrap();
    writer
        .execute_batch("BEGIN IMMEDIATE; INSERT INTO __beaver_dicts__ VALUES (1)")
        .unwrap();

    assert!(matches!(
        operation::reserve_write(&reader),
        Err(Error::SnapshotConflict)
    ));
    reader.execute_batch("ROLLBACK").unwrap();
    assert!(matches!(
        operation::reserve_write(&reader),
        Err(Error::LockTimeout)
    ));
    writer.execute_batch("COMMIT").unwrap();
    let value: i64 = reader
        .query_row("SELECT value FROM __beaver_dicts__", [], |row| row.get(0))
        .unwrap();
    assert_eq!(value, 1);
}

#[test]
fn fractional_key_rejects_non_base62_bounds() {
    assert!(matches!(
        fracdex::between(Some("!"), Some("V")),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn dictionary_json_parser_keeps_last_duplicate_property() {
    use super::json::JsonValue;
    let parsed: JsonValue = serde_json::from_str(r#"{"value":1,"value":2}"#).unwrap();
    assert_eq!(parsed.0, json!({"value": 2}));
}

#[tokio::test]
async fn dictionary_keyset_pages_and_cursor_exhaustion() {
    use crate::PageSize;

    let db = Database::open(":memory:".into()).await.unwrap();
    let dict = db.dict("pages");
    for (key, value) in [("z", 3), ("a", 2), ("A", 1)] {
        dict.set(key, json!(value), None).await.unwrap();
    }
    assert!(matches!(PageSize::new(0), Err(Error::Invalid(_))));
    assert!(matches!(PageSize::new(1025), Err(Error::Invalid(_))));
    let size = PageSize::new(2).unwrap();
    assert_eq!(dict.keys_page(None, size).await.unwrap(), ["A", "a"]);
    assert_eq!(dict.keys_page(Some("a"), size).await.unwrap(), ["z"]);
    assert_eq!(dict.values().await.unwrap(), [1, 2, 3]);
    let mut cursor = dict.items_cursor(size);
    assert_eq!(cursor.next_page().await.unwrap().len(), 2);
    assert_eq!(cursor.next_page().await.unwrap(), [("z".into(), json!(3))]);
    dict.set("zz", json!(4), None).await.unwrap();
    assert!(cursor.next_page().await.unwrap().is_empty());
    assert!(matches!(dict.delete("absent").await, Err(Error::Missing(key)) if key == "absent"));
    let session = db.session(None).await.unwrap();
    assert!(matches!(
        session.call("unknown".into(), "pages".into(), String::new(), json!(null), None).await,
        Err(Error::Invalid(message)) if message.contains("unknown operation")
    ));
}

#[tokio::test]
async fn dictionary_sqlite_denials_propagate_and_release_the_lease() {
    use crate::{LoadStrategy, PageSize};
    use std::io::Cursor;

    let db = Database::open(":memory:".into()).await.unwrap();
    let dict = db.dict("policies");
    dict.set("keep", json!(7), None).await.unwrap();
    let invalid = Cursor::new(b"{\"key\":3,\"value\":4}\n");
    let error = dict
        .import(Format::JsonLines, LoadStrategy::Append, invalid)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("requires a string key"));

    for operation in [
        "get", "contains", "count", "items", "keys", "delete", "clear", "set", "export",
    ] {
        let mut connection = db.connection.lock().await;
        connection.flush_prepared_statement_cache();
        let reads = AtomicUsize::new(0);
        connection
            .authorizer(Some(move |context: AuthContext<'_>| match context.action {
                // The first query reads credential metadata. Let it pass so the
                // denial reaches the operation under test.
                AuthAction::Select if reads.fetch_add(1, Ordering::Relaxed) > 0 => {
                    Authorization::Deny
                }
                AuthAction::Insert {
                    table_name: "__beaver_dicts__",
                }
                | AuthAction::Delete {
                    table_name: "__beaver_dicts__",
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }))
            .unwrap();
        drop(connection);
        let error = match operation {
            "get" => dict.get("keep").await.unwrap_err(),
            "contains" => dict.contains("keep").await.unwrap_err(),
            "count" => dict.count().await.unwrap_err(),
            "items" => dict.items_page(None, PageSize::DEFAULT).await.unwrap_err(),
            "keys" => dict
                .keys_page(Some("a"), PageSize::DEFAULT)
                .await
                .unwrap_err(),
            "delete" => dict.delete("keep").await.unwrap_err(),
            "clear" => dict.clear().await.unwrap_err(),
            "set" => dict.set("new", json!(8), None).await.unwrap_err(),
            "export" => dict.export(Format::Json, Vec::new()).await.unwrap_err(),
            _ => unreachable!(),
        };
        assert!(matches!(error, Error::Sql(_)), "{operation}: {error}");
        db.connection
            .lock()
            .await
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .unwrap();
    }
    assert_eq!(dict.get("keep").await.unwrap(), 7);
    assert!(!dict.contains("new").await.unwrap());
}

#[tokio::test]
async fn dictionary_security_rejects_empty_secret_bad_metadata_and_stale_handles() {
    let db = Database::open(":memory:".into()).await.unwrap();
    assert!(matches!(
        db.encrypted_dict("empty", String::new()).await,
        Err(Error::CredentialsRequired)
    ));
    let dict = db.encrypted_dict("secure", "fixture".into()).await.unwrap();
    dict.set("stored", json!(9), None).await.unwrap();
    db.connection
        .lock()
        .await
        .execute(
            "UPDATE __beaver_dicts__ SET value='AAAA' WHERE dict_name='secure' AND key='stored'",
            [],
        )
        .unwrap();
    assert!(matches!(dict.get("stored").await, Err(Error::Ciphertext)));
    db.connection
        .lock()
        .await
        .execute(
            "UPDATE __beaver_dicts__ SET value=?1 WHERE dict_name='__security__' AND key='secure'",
            [r#"{"salt":"AA==","verifier":"AA==","created_at":0}"#],
        )
        .unwrap();
    assert!(matches!(
        db.encrypted_dict("secure", "fixture".into()).await,
        Err(Error::SecurityMetadata)
    ));
    assert!(matches!(
        dict.get("stored").await,
        Err(Error::SecurityMetadata)
    ));
}

#[test]
fn json_deserializer_accepts_serde_numeric_visitors_without_losing_precision() {
    use serde::de::value::{Error as DeError, F64Deserializer, I128Deserializer, U128Deserializer};

    let signed =
        crate::deserialize_json_value(I128Deserializer::<DeError>::new(i128::MIN)).unwrap();
    assert_eq!(signed.to_string(), i128::MIN.to_string());
    let unsigned =
        crate::deserialize_json_value(U128Deserializer::<DeError>::new(u128::MAX)).unwrap();
    assert_eq!(unsigned.to_string(), u128::MAX.to_string());
    let real = crate::deserialize_json_value(F64Deserializer::<DeError>::new(1.25)).unwrap();
    assert_eq!(real, json!(1.25));
    assert!(crate::deserialize_json_value(F64Deserializer::<DeError>::new(f64::NAN)).is_err());
}

#[tokio::test]
async fn rejected_transactions_leave_connection_usable() {
    use std::time::Duration;

    let db = Database::open(":memory:".into()).await.unwrap();
    let reserved = db.session(None).await.unwrap();
    assert!(matches!(reserved.nested().await, Err(Error::Invalid(_))));
    assert!(matches!(
        db.session_with_timeout(None, Duration::ZERO).await,
        Err(Error::LockTimeout)
    ));
    reserved.finish(false).await.unwrap();
    let root = db.transaction().await.unwrap();
    let nested = root.nested().await.unwrap();
    nested.finish(true).await.unwrap();
    assert!(matches!(
        nested.finish(true).await,
        Err(Error::SessionClosed)
    ));
    root.run(|c, _| {
        c.execute_batch("CREATE TEMP TABLE unique_value (n UNIQUE ON CONFLICT ROLLBACK); INSERT INTO unique_value VALUES (1), (1)")?;
        Ok(())
    }).await.unwrap_err();
    assert!(matches!(root.finish(true).await, Err(Error::SessionClosed)));
    assert_eq!(db.dict("usable").count().await.unwrap(), 0);
}

#[test]
fn dictionary_schema_checks_incomplete_and_extra_columns_and_version() {
    for schema in [
        "CREATE TABLE __beaver_dicts__(dict_name TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY(dict_name,key))",
        "CREATE TABLE __beaver_dicts__(dict_name TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, expires_at REAL, extra TEXT, PRIMARY KEY(dict_name,key))",
    ] {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(schema).unwrap();
        assert!(
            matches!(super::initialize(&connection, false), Err(Error::UnsupportedSchema(message)) if message.contains("dictionary columns"))
        );
    }
    let connection = Connection::open_in_memory().unwrap();
    assert!(super::initialize(&connection, true).unwrap());
    connection.pragma_update(None, "user_version", 0).unwrap();
    assert!(!super::initialize(&connection, false).unwrap());
    assert!(super::initialize(&connection, true).unwrap());
}

#[test]
fn dictionary_schema_rejects_mismatched_column_attributes() {
    for (attribute, value, key) in [
        ("type", "value BLOB NOT NULL", "PRIMARY KEY(dict_name,key)"),
        ("nullability", "value TEXT", "PRIMARY KEY(dict_name,key)"),
        ("primary key position", "value TEXT NOT NULL", "PRIMARY KEY(key,dict_name)"),
    ] {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(&format!(
            "CREATE TABLE __beaver_dicts__(
                dict_name TEXT NOT NULL, key TEXT NOT NULL, {value}, expires_at REAL, {key})"
        )).unwrap();
        assert!(
            matches!(super::initialize(&connection, false), Err(Error::UnsupportedSchema(message)) if message == "unexpected dictionary columns"),
            "accepted mismatched {attribute}"
        );
    }
}

#[test]
fn dictionary_schema_rejects_trigger_with_valid_primary_key() {
    let connection = Connection::open_in_memory().unwrap();
    assert!(super::initialize(&connection, true).unwrap());
    connection.execute_batch(
        "CREATE TRIGGER forbidden AFTER INSERT ON __beaver_dicts__ BEGIN SELECT 1; END"
    ).unwrap();
    assert!(
        matches!(super::initialize(&connection, false), Err(Error::UnsupportedSchema(message)) if message == "unexpected dictionary index or trigger")
    );
    connection.execute_batch("DROP TRIGGER forbidden").unwrap();
    assert!(super::initialize(&connection, false).unwrap());

    let mut connection = connection;
    connection.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Pragma { pragma_name: "index_list", pragma_value: Some("__beaver_dicts__") } => Authorization::Deny,
        _ => Authorization::Allow,
    })).unwrap();
    assert!(matches!(super::initialize(&connection, false), Err(Error::Sql(_))));

    let trigger_reads = AtomicUsize::new(0);
    connection.authorizer(Some(move |context: AuthContext<'_>| match context.action {
        AuthAction::Read { table_name: "sqlite_master" | "sqlite_schema", column_name: "tbl_name", .. } => {
            // The first trigger probe validates the list table.
            if trigger_reads.fetch_add(1, Ordering::Relaxed) == 1 { Authorization::Deny } else { Authorization::Allow }
        }
        _ => Authorization::Allow,
    })).unwrap();
    assert!(matches!(super::initialize(&connection, false), Err(Error::Sql(_))));

}

#[test]
fn native_busy_callback_sees_cancellation_on_first_attempt() {
    use std::time::Duration;

    thread_local! {
        static CALLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    let file = tempfile::NamedTempFile::new().unwrap();
    let writer = Connection::open(file.path()).unwrap();
    let mut reader = Connection::open(file.path()).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    reader
        .busy_handler(Some(|attempt| {
            assert_eq!(attempt, 0);
            assert!(super::NATIVE_WAIT.with_borrow(|wait| {
                wait.as_ref()
                    .unwrap()
                    .cancelled
                    .load(std::sync::atomic::Ordering::Acquire)
            }));
            CALLED.set(true);
            super::sqlite_busy(attempt)
        }))
        .unwrap();
    let cancellation = super::Cancellation::new();
    let wait = super::LockWait::new(Some(Duration::from_secs(5)), &cancellation);
    let result = wait.run(|| {
        drop(cancellation);
        let error = reader.execute_batch("BEGIN IMMEDIATE").unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        Err::<(), _>(Error::from(error))
    });
    assert!(matches!(result, Err(Error::Cancelled)));
    assert!(CALLED.get());
    assert!(reader.is_autocommit());
    writer.execute_batch("ROLLBACK").unwrap();
    reader.execute_batch("BEGIN IMMEDIATE; ROLLBACK").unwrap();
}

#[tokio::test]
async fn native_open_retries_while_a_rollback_journal_reader_is_active() {
    use std::time::Duration;

    let file = tempfile::NamedTempFile::new().unwrap();
    let path = file.path().to_str().unwrap().to_owned();
    let reader = Connection::open(file.path()).unwrap();
    assert!(super::initialize(&reader, true).unwrap());
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM __beaver_dicts__")
        .unwrap();
    assert!(matches!(
        Database::open_with_timeout(path.clone(), Duration::ZERO).await,
        Err(Error::LockTimeout)
    ));
    let open = tokio::spawn(Database::open_with_timeout(path, Duration::from_secs(2)));
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(!open.is_finished(), "WAL upgrade must wait for the reader");
    reader.execute_batch("ROLLBACK").unwrap();
    let db = open.await.unwrap().unwrap();
    assert_eq!(db.dict("still-usable").count().await.unwrap(), 0);
}

#[tokio::test]
async fn native_open_rejects_non_database_bytes() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), vec![b'x'; 4096]).unwrap();
    assert!(
        matches!(Database::open(file.path().display().to_string()).await, Err(Error::UnsupportedSchema(message)) if message == "expected SQLite")
    );
}

#[tokio::test]
async fn expired_dictionary_cleanup_propagates_write_denial() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let dict = db.dict("expiring");
    db.connection
        .lock()
        .await
        .execute(
            "INSERT INTO __beaver_dicts__ VALUES ('expiring','expired','7',0)",
            [],
        )
        .unwrap();
    db.connection
        .lock()
        .await
        .authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Delete {
                table_name: "__beaver_dicts__",
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    assert!(matches!(dict.get("expired").await, Err(Error::Sql(_))));
    db.connection
        .lock()
        .await
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    assert!(matches!(dict.get("expired").await, Err(Error::Missing(_))));
    assert_eq!(dict.count().await.unwrap(), 0);
}

#[test]
fn json_deserializer_reports_unsupported_serde_input() {
    use serde::de::value::{BytesDeserializer, Error as DeError, MapDeserializer};

    let error =
        crate::deserialize_json_value(BytesDeserializer::<DeError>::new(b"binary")).unwrap_err();
    assert!(error.to_string().contains("expected a JSON value"));
    let error =
        crate::deserialize_json_value(MapDeserializer::<_, DeError>::new([(1, 2)].into_iter()))
            .unwrap_err();
    assert!(error.to_string().contains("expected a JSON object key"));
    let error = crate::deserialize_json_value(MapDeserializer::<_, DeError>::new(
        [("plain", 2)].into_iter(),
    ))
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unexpected serde_json number marker")
    );
}

#[tokio::test]
async fn rejected_security_metadata_insert_is_atomic() {
    let db = Database::open(":memory:".into()).await.unwrap();
    db.connection
        .lock()
        .await
        .authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Insert {
                table_name: "__beaver_dicts__",
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    assert!(matches!(
        db.encrypted_dict("sealed", "fixture".into()).await,
        Err(Error::Sql(_))
    ));
    db.connection
        .lock()
        .await
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    let sealed = db.encrypted_dict("sealed", "fixture".into()).await.unwrap();
    assert_eq!(sealed.count().await.unwrap(), 0);
}

#[tokio::test]
async fn dropping_transaction_outside_tokio_rolls_back() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let transaction = db.transaction().await.unwrap();
    transaction
        .dict("rollback")
        .set("pending", json!(1), None)
        .await
        .unwrap();
    std::thread::spawn(move || drop(transaction))
        .join()
        .unwrap();
    assert_eq!(db.dict("rollback").count().await.unwrap(), 0);
}

#[tokio::test]
async fn native_acquire_surfaces_sqlite_transaction_authorization_error() {
    let db = Database::open(":memory:".into()).await.unwrap();
    db.connection
        .lock()
        .await
        .authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Transaction { .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    assert!(matches!(db.transaction().await, Err(Error::Sql(_))));
    db.connection
        .lock()
        .await
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    db.transaction().await.unwrap().finish(false).await.unwrap();
}

#[tokio::test]
async fn lease_rejects_connection_already_in_transaction() {
    let db = Database::open(":memory:".into()).await.unwrap();
    db.connection.lock().await.execute_batch("BEGIN").unwrap();
    assert!(matches!(
        db.session(None).await,
        Err(Error::UnusableConnection)
    ));
    db.connection
        .lock()
        .await
        .execute_batch("ROLLBACK")
        .unwrap();
    assert_eq!(db.dict("usable").count().await.unwrap(), 0);
}

#[test]
fn dictionary_index_and_trigger_introspection_propagates_denials() {
    for deny_index in [false, true] {
        let mut c = Connection::open_in_memory().unwrap();
        assert!(super::initialize(&c, true).unwrap());
        c.authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Pragma {
                pragma_name: "index_list",
                ..
            } if deny_index => Authorization::Deny,
            AuthAction::Read {
                table_name: "sqlite_master",
                column_name: "tbl_name",
                ..
            } if !deny_index => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
        assert!(matches!(super::initialize(&c, false), Err(Error::Sql(_))));
    }
}

#[test]
fn credential_creation_propagates_namespace_lookup_denial() {
    let mut c = Connection::open_in_memory().unwrap();
    assert!(super::initialize(&c, true).unwrap());
    let selects = AtomicUsize::new(0);
    c.authorizer(Some(move |context: AuthContext<'_>| match context.action {
        AuthAction::Select if selects.fetch_add(1, Ordering::Relaxed) > 0 => Authorization::Deny,
        _ => Authorization::Allow,
    }))
    .unwrap();
    assert!(matches!(
        crate::security::Credential::open(&c, "sealed", "fixture"),
        Err(Error::Sql(_))
    ));
}

#[tokio::test]
async fn native_open_rejects_immutable_rollback_journal_database() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let connection = Connection::open(file.path()).unwrap();
    assert!(super::initialize(&connection, true).unwrap());
    drop(connection);
    let path = format!("file:{}?immutable=1", file.path().display());
    assert!(
        matches!(Database::open(path).await, Err(Error::UnsupportedSchema(message)) if message == "cannot enable WAL (journal mode delete)")
    );
}

#[tokio::test]
async fn dictionary_scan_propagates_output_failure_without_consuming_rows() {
    struct BrokenSink(usize);
    impl std::io::Write for BrokenSink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.0 == 0 {
                return Err(std::io::Error::other("sink closed"));
            }
            let written = self.0.min(bytes.len());
            self.0 -= written;
            Ok(written)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let db = Database::open(":memory:".into()).await.unwrap();
    let dict = db.dict("export");
    dict.set("keep", json!(1), None).await.unwrap();
    for (format, limit) in [
        (Format::JsonLines, 0),
        (Format::Json, b"{\"metadata\":".len()),
    ] {
        let Err(error) = dict.export(format, BrokenSink(limit)).await else {
            panic!("expected broken sink error");
        };
        assert!(error.to_string().contains("sink closed"));
    }
    assert_eq!(dict.get("keep").await.unwrap(), 1);
}

#[tokio::test]
async fn invalidated_sqlite_transaction_cannot_run_or_finish_as_autocommit() {
    let db = Database::open(":memory:".into()).await.unwrap();
    for finish in [false, true] {
        let session = db.transaction().await.unwrap();
        session
            .dict("pending")
            .set("key", json!(4), None)
            .await
            .unwrap();
        // Simulate a lower-level rollback before the next session operation.
        session
            .shared()
            .unwrap()
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .connection()
            .execute_batch("ROLLBACK")
            .unwrap();
        let error = if finish {
            session.finish(true).await.unwrap_err()
        } else {
            session
                .dict("pending")
                .set("key", json!(5), None)
                .await
                .unwrap_err()
        };
        assert!(matches!(error, Error::SessionClosed));
        drop(session);
        assert_eq!(db.dict("pending").count().await.unwrap(), 0);
    }
}

#[tokio::test]
async fn exhausted_sqlite_retry_budget_stops_immediately() {
    use std::time::Duration;

    let cancellation = super::Cancellation::new();
    let wait = super::LockWait::new(Some(Duration::ZERO), &cancellation);
    assert!(matches!(wait.retry().await, Err(Error::LockTimeout)));
}

#[tokio::test]
async fn native_open_retries_wal_upgrade_with_a_reserved_writer() {
    use std::time::Duration;

    let file = tempfile::NamedTempFile::new().unwrap();
    let path = file.path().to_str().unwrap().to_owned();
    let writer = Connection::open(file.path()).unwrap();
    assert!(super::initialize(&writer, true).unwrap());
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(matches!(
        Database::open_with_timeout(path.clone(), Duration::ZERO).await,
        Err(Error::LockTimeout)
    ));
    let opening = tokio::spawn(Database::open_with_timeout(path, Duration::from_secs(2)));
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !opening.is_finished(),
        "WAL upgrade must wait for the writer"
    );
    writer.execute_batch("ROLLBACK").unwrap();
    let db = opening.await.unwrap().unwrap();
    assert_eq!(db.dict("still-usable").count().await.unwrap(), 0);
}
