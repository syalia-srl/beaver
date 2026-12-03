//! Line and branch coverage for the channel module's error and guard paths.
//!
//! The happy paths live in the integration tests; these cases reach the
//! schema refusals, the timestamp collision retry, a hand-edited payload and
//! the registry accessors that no public call exercises in normal use.

use super::*;
use crate::channel_schema;
use rusqlite::Connection;

fn schema() -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    assert!(channel_schema::initialize(&connection, true).unwrap());
    connection
}

fn table_rows(connection: &Connection) -> i64 {
    connection
        .query_row("SELECT count(*) FROM __beaver_pubsub_log__", [], |row| {
            row.get(0)
        })
        .unwrap()
}

#[test]
fn schema_creates_the_released_shape_and_accepts_it_again() {
    let connection = Connection::open_in_memory().unwrap();
    assert!(!channel_schema::initialize(&connection, false).unwrap());
    assert!(channel_schema::initialize(&connection, true).unwrap());
    assert_eq!(table_rows(&connection), 0);
    assert!(channel_schema::initialize(&connection, false).unwrap());
    let index: String = connection
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='idx_pubsub_channel_timestamp'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(index.contains("channel_name, timestamp"));
}

#[test]
fn schema_repairs_a_missing_index_only_when_it_may_write() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE __beaver_pubsub_log__ (
                timestamp REAL PRIMARY KEY,
                channel_name TEXT NOT NULL,
                message_payload TEXT NOT NULL
            )",
        )
        .unwrap();
    assert!(!channel_schema::initialize(&connection, false).unwrap());
    assert!(channel_schema::initialize(&connection, true).unwrap());
    assert!(channel_schema::initialize(&connection, false).unwrap());
}

#[test]
fn schema_refuses_a_foreign_table_a_view_and_a_trigger() {
    let cases = [
        "CREATE TABLE __beaver_pubsub_log__ (a TEXT)",
        "CREATE VIEW __beaver_pubsub_log__ AS SELECT 1 AS x",
    ];
    for sql in cases {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(sql).unwrap();
        assert!(matches!(
            channel_schema::initialize(&connection, true),
            Err(Error::UnsupportedSchema(_))
        ));
    }

    let connection = schema();
    connection
        .execute_batch(
            "CREATE TRIGGER guard AFTER INSERT ON __beaver_pubsub_log__
             BEGIN SELECT 1; END",
        )
        .unwrap();
    assert!(matches!(
        channel_schema::initialize(&connection, false),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn schema_checks_legacy_and_modified_publication_order() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let mut connection = schema();
    connection
        .authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                column_name: "tbl_name",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    assert!(matches!(
        channel_schema::initialize(&connection, false),
        Err(Error::Sql(_))
    ));
    connection
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();

    for trigger in ["delete", "insert"] {
        let connection = schema();
        connection
            .execute_batch(&format!(
                "DROP TRIGGER beaver_pubsub_order_{trigger};
             CREATE TRIGGER beaver_pubsub_order_{trigger}
             AFTER INSERT ON __beaver_pubsub_log__ BEGIN SELECT 1; END;"
            ))
            .unwrap();
        assert!(matches!(
            channel_schema::initialize(&connection, false),
            Err(Error::UnsupportedSchema(_))
        ));
    }

    connection
        .execute_batch(
            "DROP TRIGGER beaver_pubsub_order_insert;
         DROP TRIGGER beaver_pubsub_order_delete;",
        )
        .unwrap();
    assert!(matches!(
        channel_schema::initialize(&connection, false),
        Err(Error::UnsupportedSchema(_))
    ));
    connection
        .execute_batch("DROP TABLE __beaver_pubsub_order__")
        .unwrap();
    assert!(!channel_schema::initialize(&connection, false).unwrap());
    assert!(channel_schema::initialize(&connection, true).unwrap());
}

#[test]
fn schema_refuses_wrong_columns_and_key() {
    let wrong_columns = Connection::open_in_memory().unwrap();
    wrong_columns
        .execute_batch(
            "CREATE TABLE __beaver_pubsub_log__ (
                timestamp TEXT PRIMARY KEY,
                channel_name TEXT NOT NULL,
                message_payload TEXT NOT NULL
            )",
        )
        .unwrap();
    assert!(matches!(
        channel_schema::initialize(&wrong_columns, true),
        Err(Error::UnsupportedSchema(_))
    ));

    let wrong_key = Connection::open_in_memory().unwrap();
    wrong_key
        .execute_batch(
            "CREATE TABLE __beaver_pubsub_log__ (
                timestamp REAL,
                channel_name TEXT NOT NULL,
                message_payload TEXT NOT NULL,
                PRIMARY KEY (timestamp, channel_name)
            )",
        )
        .unwrap();
    assert!(matches!(
        channel_schema::initialize(&wrong_key, true),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn schema_refuses_a_wrong_or_misnamed_index() {
    let wrong_columns = Connection::open_in_memory().unwrap();
    wrong_columns
        .execute_batch(
            "CREATE TABLE __beaver_pubsub_log__ (
                timestamp REAL PRIMARY KEY,
                channel_name TEXT NOT NULL,
                message_payload TEXT NOT NULL
            );
             CREATE INDEX idx_pubsub_channel_timestamp
                ON __beaver_pubsub_log__ (channel_name)",
        )
        .unwrap();
    assert!(matches!(
        channel_schema::initialize(&wrong_columns, true),
        Err(Error::UnsupportedSchema(_))
    ));

    let partial = Connection::open_in_memory().unwrap();
    partial
        .execute_batch(
            "CREATE TABLE __beaver_pubsub_log__ (
                timestamp REAL PRIMARY KEY,
                channel_name TEXT NOT NULL,
                message_payload TEXT NOT NULL
            );
             CREATE INDEX idx_pubsub_channel_timestamp
                ON __beaver_pubsub_log__ (channel_name, timestamp)
                WHERE timestamp > 0",
        )
        .unwrap();
    assert!(matches!(
        channel_schema::initialize(&partial, true),
        Err(Error::UnsupportedSchema(_))
    ));

    let replaced = Connection::open_in_memory().unwrap();
    replaced
        .execute_batch(
            "CREATE TABLE __beaver_pubsub_log__ (
                timestamp REAL PRIMARY KEY,
                channel_name TEXT NOT NULL,
                message_payload TEXT NOT NULL
            );
             CREATE TABLE idx_pubsub_channel_timestamp (x TEXT)",
        )
        .unwrap();
    assert!(matches!(
        channel_schema::initialize(&replaced, true),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn insert_nudges_timestamp_collisions_and_then_reports_them() {
    let connection = schema();
    let mut stamp = 100.0;
    for rows in 1..=COLLISION_RETRIES + 1 {
        let inserted = insert(&connection, stamp, "c", "1").unwrap();
        assert_eq!(table_rows(&connection), rows as i64);
        assert!(inserted >= stamp);
        stamp = inserted;
    }
    assert!(insert(&connection, 100.0, "c", "1").is_err());
}

#[test]
fn insert_does_not_retry_a_trigger_failure_as_a_collision() {
    let connection = schema();
    connection
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE INSERT ON __beaver_pubsub_log__
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .unwrap();
    match insert(&connection, 1.0, "c", "1") {
        Err(Error::Sql(rusqlite::Error::SqliteFailure(code, _))) => {
            assert_eq!(code.extended_code, rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER)
        }
        other => panic!("expected the trigger error, got {other:?}"),
    }
    assert_eq!(table_rows(&connection), 0);
}

#[test]
fn insert_reports_a_missing_table() {
    let connection = Connection::open_in_memory().unwrap();
    assert!(matches!(
        insert(&connection, 1.0, "c", "1"),
        Err(Error::Sql(_))
    ));
}

#[test]
fn history_keeps_a_hand_edited_payload_for_the_host_to_parse() {
    let connection = schema();
    connection
        .execute(
            "INSERT INTO __beaver_pubsub_log__ (timestamp, channel_name, message_payload)
             VALUES (1.0, 'c', 'not json')",
            [],
        )
        .unwrap();
    let messages = history(&connection, "c", 10).unwrap();
    assert_eq!(messages[0].payload, "not json");
}

#[test]
fn a_buffered_row_keeps_a_hand_edited_payload_for_the_host_to_parse() {
    let buffered = Buffered {
        channel: "c".into(),
        raw: "not json".into(),
        timestamp: 1.0,
    };
    assert_eq!(buffered.into_message().payload, "not json");
}

#[tokio::test]
async fn names_and_registration_metadata_are_visible() {
    let database = Database::open(":memory:".into()).await.unwrap();
    let channel = database.channel("named").unwrap();
    assert_eq!(channel.name(), "named");
    assert!(matches!(database.channel(""), Err(Error::Invalid(_))));
    let subscription = channel.listen().await.unwrap();
    assert_eq!(subscription.channel(), "named");
    assert!(subscription.since() > 0.0);
    assert_eq!(database.channels().subscribers(), 1);
    subscription.close();
    assert_eq!(database.channels().subscribers(), 0);
    drop(subscription);
}

#[test]
fn the_registry_reports_missing_ids_without_panicking() {
    let hub = Hub::new();
    assert_eq!(hub.subscribers(), 0);
    let first = hub.register("a", 1);
    let second = hub.register("b", 2);
    assert_ne!(first, second);
    assert_eq!(hub.subscribers(), 2);
    assert!(hub.pop(first).is_none());
    hub.unregister(first);
    assert_eq!(hub.subscribers(), 1);
    hub.unregister(first);
    assert_eq!(hub.subscribers(), 1);
    hub.unregister(second);
    assert_eq!(hub.subscribers(), 0);
}

#[tokio::test]
async fn publish_returns_the_stored_timestamp() {
    let database = Database::open(":memory:".into()).await.unwrap();
    let channel = database.channel("c").unwrap();
    let stamp = channel.publish(&serde_json::json!(1)).await.unwrap();
    let history = channel.history(1).await.unwrap();
    assert_eq!(history[0].timestamp, stamp);
}

#[tokio::test]
async fn a_closed_subscription_reports_closed() {
    let database = Database::open(":memory:".into()).await.unwrap();
    let channel = database.channel("c").unwrap();
    let subscription = channel.listen().await.unwrap();
    subscription.close();
    assert!(matches!(subscription.next().await, Err(Error::Invalid(_))));
}

#[test]
fn now_is_after_the_epoch() {
    assert!(now().unwrap() > 0.0);
}

#[test]
fn insert_reports_a_non_constraint_write_error() {
    let connection = schema();
    connection.execute_batch("PRAGMA query_only=ON").unwrap();
    assert!(insert(&connection, 1.0, "c", "1").is_err());
}

#[test]
fn an_idle_hub_resets_its_mark_for_the_next_first_subscriber() {
    let hub = Hub::new();
    let first = hub.register("a", 10);
    assert_eq!(hub.mark(), 10);
    hub.unregister(first);
    // Empty again: the next subscriber starts at its own instant so an idle
    // backlog is not read and filtered row by row.
    let second = hub.register("b", 20);
    assert_eq!(hub.mark(), 20);
    // A second live subscriber does not move the mark backwards or forwards.
    let third = hub.register("c", 30);
    assert_eq!(hub.mark(), 20);
    assert_eq!(hub.subscribers(), 2);
    hub.unregister(second);
    hub.unregister(third);
}

#[test]
fn only_lock_timeouts_are_recoverable() {
    assert!(recoverable(&Error::LockTimeout));
    assert!(!recoverable(&Error::Invalid("closed".into())));
    assert!(!recoverable(&Error::SessionClosed));
}

#[tokio::test]
async fn a_wake_that_lands_before_the_sleep_is_not_lost() {
    let hub = Hub::new();
    let observed = hub.generation();
    hub.wake();
    tokio::time::timeout(std::time::Duration::from_millis(20), hub.idle(observed))
        .await
        .expect("the recorded wake was lost before the wait");
}

#[tokio::test]
async fn clock_jumps_and_reused_timestamps_do_not_move_live_boundaries() {
    let database = Database::open(":memory:".into()).await.unwrap();
    let channel = database.channel("clock").unwrap();
    let publish = |raw, stamp| channel.publish_raw_with_clock(raw, move || Ok(stamp));

    publish("0", 10_000.0).await.unwrap();
    let first = channel.listen_with_clock(|| Ok(500.0)).await.unwrap();
    assert_eq!(first.since(), 500.0);
    publish("1", 100.0).await.unwrap();
    publish("2", 20_000.0).await.unwrap();
    let second = channel.listen_with_clock(|| Ok(70.0)).await.unwrap();
    publish("3", -5.0).await.unwrap();

    let received = first.next().await.unwrap();
    assert_eq!(
        (received.payload.as_str(), received.timestamp),
        ("1", 100.0)
    );
    // Both queues have been pumped. Deleting durable history preserves
    // buffered messages, and reusing a timestamp creates a new sequence.
    channel.clear().await.unwrap();
    publish("4", -5.0).await.unwrap();
    for (subscription, payloads) in [(&first, &["2", "3", "4"][..]), (&second, &["3", "4"][..])] {
        for payload in payloads {
            assert_eq!(subscription.next().await.unwrap().payload, *payload);
        }
    }

    publish("5", 41.0).await.unwrap();
    channel.clear().await.unwrap();
    publish("6", 41.0).await.unwrap();
    for subscription in [&first, &second] {
        assert_eq!(subscription.next().await.unwrap().payload, "6");
        database.channels().pump(&database).await.unwrap();
        assert!(database.channels().pop(subscription.id).is_none());
    }
}

#[test]
fn wall_clock_before_the_epoch_is_valid_metadata() {
    assert_eq!(wall_timestamp(UNIX_EPOCH - Duration::from_secs(2)), -2.0);
}
