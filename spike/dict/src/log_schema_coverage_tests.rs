use super::*;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, OpenFlags};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const TABLE_DDL: &str = "CREATE TABLE __beaver_logs__ (
    log_name TEXT NOT NULL,
    timestamp REAL NOT NULL,
    data TEXT NOT NULL,
    PRIMARY KEY (log_name, timestamp)
)";
const INDEX_DDL: &str = "CREATE INDEX idx_logs_timestamp ON __beaver_logs__ (log_name, timestamp)";

#[test]
fn create_read_and_idempotent_paths() {
    let connection = Connection::open_in_memory().unwrap();
    assert!(!initialize(&connection, false).unwrap());
    assert!(initialize(&connection, true).unwrap());
    assert!(initialize(&connection, true).unwrap());
    assert!(initialize(&connection, false).unwrap());
}

#[test]
fn missing_order_index_is_repaired_only_in_write_mode() {
    let connection = Connection::open_in_memory().unwrap();
    initialize(&connection, true).unwrap();
    connection
        .execute_batch("DROP INDEX idx_logs_timestamp")
        .unwrap();
    assert!(!initialize(&connection, false).unwrap());
    assert!(initialize(&connection, true).unwrap());
}

#[test]
fn missing_field_tables_are_reported_and_created() {
    let connection = Connection::open_in_memory().unwrap();
    initialize(&connection, true).unwrap();
    connection
        .execute_batch("DROP TABLE __beaver_field_index_manifest__")
        .unwrap();
    assert!(!initialize(&connection, false).unwrap());
    assert!(initialize(&connection, true).unwrap());
}

#[test]
fn rejects_views_and_wrong_columns() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch("CREATE VIEW __beaver_logs__ AS SELECT 1 AS log_name")
        .unwrap();
    assert!(matches!(
        initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));

    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch("CREATE TABLE __beaver_logs__ (log_name TEXT)")
        .unwrap();
    assert!(matches!(
        initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn rejects_wrong_primary_key_and_order_index() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE __beaver_logs__ (
                 log_name TEXT NOT NULL,
                 timestamp REAL NOT NULL,
                 data TEXT NOT NULL,
                 PRIMARY KEY (data, timestamp)
             )",
        )
        .unwrap();
    assert!(matches!(
        initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));

    let connection = Connection::open_in_memory().unwrap();
    connection.execute_batch(TABLE_DDL).unwrap();
    connection
        .execute_batch("CREATE UNIQUE INDEX idx_logs_timestamp ON __beaver_logs__ (log_name)")
        .unwrap();
    assert!(matches!(
        initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));

    let connection = Connection::open_in_memory().unwrap();
    connection.execute_batch(TABLE_DDL).unwrap();
    connection
        .execute_batch("CREATE INDEX idx_logs_timestamp ON __beaver_logs__ (timestamp)")
        .unwrap();
    assert!(matches!(
        initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn accepts_the_released_index_layout() {
    let connection = Connection::open_in_memory().unwrap();
    connection.execute_batch(TABLE_DDL).unwrap();
    connection.execute_batch(INDEX_DDL).unwrap();
    assert!(initialize(&connection, true).unwrap());
}

#[test]
fn create_table_propagates_a_read_only_error() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let reader =
        Connection::open_with_flags(file.path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let error = initialize(&reader, true).unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
}

#[test]
fn create_order_index_propagates_a_read_only_error() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let writable = Connection::open(file.path()).unwrap();
    writable.execute_batch(TABLE_DDL).unwrap();
    drop(writable);
    let reader =
        Connection::open_with_flags(file.path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let error = initialize(&reader, true).unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
}

#[test]
fn column_probe_propagates_pragma_authorization_error() {
    let mut connection = Connection::open_in_memory().unwrap();
    initialize(&connection, true).unwrap();
    connection
        .authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Pragma {
                pragma_name: "table_xinfo",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    let error = initialize(&connection, false).unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
}

#[test]
fn order_index_existence_probe_propagates_authorization_error() {
    let mut connection = Connection::open_in_memory().unwrap();
    initialize(&connection, true).unwrap();
    let seen = Arc::new(AtomicUsize::new(0));
    let calls = seen.clone();
    connection
        .authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name,
                column_name: "name",
            } if table_name == "sqlite_master" || table_name == "sqlite_schema" => {
                if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    Authorization::Allow
                } else {
                    Authorization::Deny
                }
            }
            _ => Authorization::Allow,
        }))
        .unwrap();
    let error = initialize(&connection, false).unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
    assert!(seen.load(Ordering::Relaxed) >= 2);
}

#[test]
fn order_index_lookup_propagates_pragma_authorization_error() {
    let mut connection = Connection::open_in_memory().unwrap();
    initialize(&connection, true).unwrap();
    connection
        .authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Pragma {
                pragma_name: "index_list",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    let error = initialize(&connection, false).unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
}

#[test]
fn coverage_stamp_that_is_not_a_table_is_rejected() {
    let connection = Connection::open_in_memory().unwrap();
    connection.execute_batch(TABLE_DDL).unwrap();
    connection.execute_batch(INDEX_DDL).unwrap();
    connection
        .execute_batch("CREATE VIEW __beaver_log_coverage__ AS SELECT 'x' AS log_name")
        .unwrap();
    assert!(matches!(
        initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn missing_coverage_stamp_is_reported_only_in_read_mode() {
    let connection = Connection::open_in_memory().unwrap();
    connection.execute_batch(TABLE_DDL).unwrap();
    connection.execute_batch(INDEX_DDL).unwrap();
    assert!(!initialize(&connection, false).unwrap());
    assert!(initialize(&connection, true).unwrap());
}

#[test]
fn coverage_column_probe_propagates_pragma_authorization_error() {
    let mut connection = Connection::open_in_memory().unwrap();
    initialize(&connection, true).unwrap();
    let seen = Arc::new(AtomicUsize::new(0));
    let calls = seen.clone();
    connection
        .authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Pragma {
                pragma_name: "table_xinfo",
                ..
            } => {
                if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    Authorization::Allow
                } else {
                    Authorization::Deny
                }
            }
            _ => Authorization::Allow,
        }))
        .unwrap();
    let error = initialize(&connection, false).unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
    assert!(seen.load(Ordering::Relaxed) >= 2);
}

#[test]
fn coverage_stamp_with_unexpected_columns_is_rejected() {
    let connection = Connection::open_in_memory().unwrap();
    connection.execute_batch(TABLE_DDL).unwrap();
    connection.execute_batch(INDEX_DDL).unwrap();
    connection
        .execute_batch("CREATE TABLE __beaver_log_coverage__ (other TEXT)")
        .unwrap();
    assert!(matches!(
        initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn trigger_probe_propagates_authorization_error() {
    let mut connection = Connection::open_in_memory().unwrap();
    initialize(&connection, true).unwrap();
    connection
        .authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name,
                column_name: "sql",
            } if table_name == "sqlite_master" || table_name == "sqlite_schema" => {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }))
        .unwrap();
    let error = initialize(&connection, false).unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
}

#[test]
fn trigger_with_a_different_body_is_rejected() {
    let connection = Connection::open_in_memory().unwrap();
    initialize(&connection, true).unwrap();
    connection
        .execute_batch(
            "DROP TRIGGER trg_logs_coverage_insert;
             CREATE TRIGGER trg_logs_coverage_insert
             AFTER INSERT ON __beaver_logs__
             BEGIN SELECT 1; END",
        )
        .unwrap();
    assert!(matches!(
        initialize(&connection, false),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn object_that_is_not_a_trigger_is_rejected() {
    let connection = Connection::open_in_memory().unwrap();
    initialize(&connection, true).unwrap();
    connection
        .execute_batch(
            "DROP TRIGGER trg_logs_coverage_insert;
             CREATE TABLE trg_logs_coverage_insert (value TEXT)",
        )
        .unwrap();
    assert!(matches!(
        initialize(&connection, false),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn missing_trigger_is_reported_only_in_read_mode() {
    let connection = Connection::open_in_memory().unwrap();
    initialize(&connection, true).unwrap();
    connection
        .execute_batch("DROP TRIGGER trg_logs_coverage_delete")
        .unwrap();
    assert!(!initialize(&connection, false).unwrap());
    assert!(initialize(&connection, true).unwrap());
}

#[test]
fn partial_order_index_is_rejected() {
    let connection = Connection::open_in_memory().unwrap();
    connection.execute_batch(TABLE_DDL).unwrap();
    connection
        .execute_batch(
            "CREATE INDEX idx_logs_timestamp ON __beaver_logs__ (log_name, timestamp)
             WHERE log_name IS NOT NULL",
        )
        .unwrap();
    assert!(matches!(
        initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));
}
