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
