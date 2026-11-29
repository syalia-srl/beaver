use super::*;
use rusqlite::Connection;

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
