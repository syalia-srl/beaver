//! Fault-injection tests for queue paths that public calls cannot reach.

use super::{QueueItem, decode, parse};
use crate::{Database, Error, Format, queue_schema};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use web_time::Instant;

async fn database() -> Database {
    Database::open(":memory:".into()).await.unwrap()
}

#[tokio::test]
async fn managed_dequeue_respects_peer_lease_and_transaction_scope() {
    let db = database().await;
    let mut queue = db.queue("managed").unwrap();
    queue.use_manager_lock = true;
    queue.put(json!(1), 0.0).await.unwrap();

    let peer = db.lock("__internal_lock__queue__managed").unwrap();
    assert!(peer.acquire(false).await.unwrap());
    let result = queue.get(true, Some(Duration::ZERO)).await;
    assert!(matches!(result, Err(Error::QueueTimeout)));
    assert_eq!(queue.count().await.unwrap(), 1);
    peer.release().await.unwrap();
    assert_eq!(queue.get(false, None).await.unwrap().data, json!(1));

    queue.put(json!(2), 0.0).await.unwrap();
    let tx = db.transaction().await.unwrap();
    let mut scoped = tx.queue("managed").unwrap();
    scoped.use_manager_lock = true;
    assert_eq!(scoped.get(false, None).await.unwrap().data, json!(2));
    tx.finish(false).await.unwrap();
    assert_eq!(queue.get(false, None).await.unwrap().data, json!(2));
}

#[tokio::test]
async fn expired_deadline_after_decoding_preserves_the_item() {
    let db = database().await;
    let queue = db.queue("deadline").unwrap();
    queue.put(json!("kept"), 0.0).await.unwrap();
    let result: crate::Result<Option<QueueItem<Value>>> = queue
        .try_pop(
            Arc::new(|item| decode(item, parse)),
            Some((Instant::now(), Duration::ZERO)),
        )
        .await;
    assert!(matches!(result, Err(Error::QueueTimeout)));
    assert_eq!(queue.count().await.unwrap(), 1);
}

#[tokio::test]
async fn blocked_get_propagates_has_item_authorization_error() {
    let db = database().await;
    let queue = db.queue("probe").unwrap();
    deny_reads(&db, true).await;
    let error = queue
        .get(true, Some(Duration::from_millis(20)))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
    deny_reads(&db, false).await;
    assert_eq!(queue.count().await.unwrap(), 0);
}

#[tokio::test]
async fn count_propagates_read_authorization_error() {
    let db = database().await;
    let queue = db.queue("probe").unwrap();
    deny_reads(&db, true).await;
    let error = queue.count().await.unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
    deny_reads(&db, false).await;
    assert_eq!(queue.count().await.unwrap(), 0);
}

#[tokio::test]
async fn json_dump_propagates_clock_query_error() {
    let db = database().await;
    let queue = db.queue("clock").unwrap();
    queue.put(json!(1), 0.0).await.unwrap();
    db.connection
        .lock()
        .await
        .authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Select => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    let error = queue.dump(Format::Json, Vec::new()).await.unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
    db.connection
        .lock()
        .await
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    let bytes = queue.dump(Format::Json, Vec::new()).await.unwrap();
    let document: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(document["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn json_dump_propagates_metadata_write_error() {
    #[derive(Debug)]
    struct FailSecondWrite(usize);
    impl std::io::Write for FailSecondWrite {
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
    let queue = db.queue("sink").unwrap();
    queue.put(json!(1), 0.0).await.unwrap();
    let budget = b"{\"metadata\":".len();
    let error = queue
        .dump(Format::Json, FailSecondWrite(budget))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Json(_)), "{error}");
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
    assert!(!queue_schema::initialize(&reader, false).unwrap());
    assert!(matches!(
        queue_schema::initialize(&reader, true),
        Err(Error::Sql(rusqlite::Error::SqliteFailure(error, _)))
            if error.code == ErrorCode::ReadOnly
    ));
}

#[test]
fn schema_column_check_propagates_function_error() {
    let connection = Connection::open_in_memory().unwrap();
    assert!(queue_schema::initialize(&connection, true).unwrap());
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
    let error = queue_schema::initialize(&connection, false).unwrap_err();
    assert!(matches!(error, Error::Sql(_)));
    assert!(error.to_string().contains("column check failed"));
}

#[test]
fn schema_index_lookup_propagates_authorization_error() {
    let mut connection = Connection::open_in_memory().unwrap();
    assert!(queue_schema::initialize(&connection, true).unwrap());
    let columns_checked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let denied = columns_checked.clone();
    connection
        .authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Pragma {
                pragma_name: "table_xinfo",
                ..
            } => {
                columns_checked.store(true, std::sync::atomic::Ordering::Relaxed);
                Authorization::Allow
            }
            AuthAction::Read {
                table_name: "sqlite_master",
                column_name: "name",
                ..
            } if denied.load(std::sync::atomic::Ordering::Relaxed) => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    let error = queue_schema::initialize(&connection, false).unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
}

#[test]
fn schema_index_creation_propagates_read_only_error() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let writable = Connection::open(file.path()).unwrap();
    assert!(queue_schema::initialize(&writable, true).unwrap());
    writable
        .execute_batch("DROP INDEX idx_priority_queue_order")
        .unwrap();
    drop(writable);
    let reader =
        Connection::open_with_flags(file.path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert!(matches!(
        queue_schema::initialize(&reader, true),
        Err(Error::Sql(rusqlite::Error::SqliteFailure(error, _)))
            if error.code == ErrorCode::ReadOnly
    ));
}

#[test]
fn schema_index_check_propagates_authorizer_error() {
    let mut connection = Connection::open_in_memory().unwrap();
    assert!(queue_schema::initialize(&connection, true).unwrap());
    connection
        .authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Pragma {
                pragma_name: "index_list",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    let error = queue_schema::initialize(&connection, false).unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
}

async fn deny_reads(db: &Database, deny: bool) {
    let action = if deny {
        Some(
            (|context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name: "__beaver_priority_queues__",
                    column_name: "queue_name",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }) as fn(AuthContext<'_>) -> Authorization,
        )
    } else {
        None
    };
    db.connection.lock().await.authorizer(action).unwrap();
}
