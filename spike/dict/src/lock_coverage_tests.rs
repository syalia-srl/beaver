//! Coverage suite for the lock manager and its released schema.
//!
//! Separate from `lock.rs` because the shared-core gate refuses inline
//! `#[cfg(test)]` blocks in instrumented sources.

use super::{Probe, Registration, insert, jitter, probe};
use crate::{Database, Error, LockOptions, lock_schema};
use rusqlite::Connection;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use std::{
    path::Path,
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};
use tempfile::{NamedTempFile, tempdir};

fn options(poll: u64, timeout: Option<u64>, ttl: u64) -> LockOptions {
    LockOptions {
        timeout: timeout.map(Duration::from_millis),
        lock_ttl: Duration::from_millis(ttl),
        poll_interval: Duration::from_millis(poll),
    }
}

fn rows(path: &Path) -> i64 {
    let connection = Connection::open(path).unwrap();
    connection.busy_timeout(Duration::from_secs(10)).unwrap();
    connection
        .query_row("SELECT count(*) FROM __beaver_lock_waiters__", [], |row| {
            row.get(0)
        })
        .unwrap()
}

async fn wait_rows(path: &Path, expected: i64) {
    let start = Instant::now();
    while rows(path) != expected {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "expected {expected} rows, saw {}",
            rows(path)
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

#[tokio::test]
async fn acquire_is_reentrant_and_release_is_a_noop_when_idle() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let lock = db.lock("mutex").unwrap();
    assert!(!lock.acquired());
    assert!(lock.acquire(true).await.unwrap());
    assert!(lock.acquired());
    // A second acquire on the same handle is the 2.5 fast path.
    assert!(lock.acquire(true).await.unwrap());
    lock.release().await.unwrap();
    assert!(!lock.acquired());
    lock.release().await.unwrap();
    assert!(!lock.renew(None).await.unwrap());
}

#[tokio::test]
async fn two_handles_exclude_and_nonblocking_leaves_the_first_in_place() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("locks.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let first = db.lock("exclusive").unwrap();
    let second = db.lock("exclusive").unwrap();
    assert!(first.acquire(false).await.unwrap());
    assert!(!second.acquire(false).await.unwrap());
    assert!(!second.acquired());
    assert_eq!(rows(&path), 1);
    first.release().await.unwrap();
    assert!(second.acquire(false).await.unwrap());
    assert_eq!(rows(&path), 1);
    assert!(second.clear().await.unwrap());
    assert!(!second.acquired());
    assert_eq!(rows(&path), 0);
    assert!(!second.clear().await.unwrap());
}

#[tokio::test]
async fn waiters_acquire_in_insertion_order() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("order.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let holder = db.lock("fair").unwrap();
    assert!(holder.acquire(false).await.unwrap());

    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut tasks = Vec::new();
    for n in 0..3 {
        let lock = db
            .lock_with("fair", options(5, Some(5_000), 5_000))
            .unwrap();
        let seen = seen.clone();
        tasks.push(tokio::spawn(async move {
            assert!(lock.acquire(true).await.unwrap());
            seen.lock().unwrap().push(n);
            lock.release().await.unwrap();
        }));
        wait_rows(&path, 2 + n as i64).await;
    }
    holder.release().await.unwrap();
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(*seen.lock().unwrap(), [0, 1, 2]);
    assert_eq!(rows(&path), 0);
}

#[tokio::test]
async fn a_timeout_returns_false_and_removes_the_waiter() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("timeout.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let holder = db.lock("timeout").unwrap();
    assert!(holder.acquire(false).await.unwrap());

    let waiter = db
        .lock_with("timeout", options(5, Some(60), 5_000))
        .unwrap();
    let start = Instant::now();
    assert!(!waiter.acquire(true).await.unwrap());
    assert!(start.elapsed() >= Duration::from_millis(60));
    assert_eq!(rows(&path), 1);

    // `timeout=0` still probes once, as 2.5 does after the poll.
    let zero = db
        .lock_with(
            "timeout",
            LockOptions {
                timeout: Some(Duration::ZERO),
                ..LockOptions::default()
            },
        )
        .unwrap();
    assert!(!zero.acquire(true).await.unwrap());
    assert_eq!(rows(&path), 1);

    // A free lock with a zero timeout acquires.
    holder.release().await.unwrap();
    assert!(zero.acquire(true).await.unwrap());
    assert_eq!(rows(&path), 1);
}

#[tokio::test]
async fn expiry_steals_a_crashed_holder_and_release_stays_owner_scoped() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("expiry.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let crashed = db.lock_with("lease", options(5, None, 60)).unwrap();
    assert!(crashed.acquire(false).await.unwrap());
    tokio::time::sleep(Duration::from_millis(120)).await;

    let next = db.lock("lease").unwrap();
    assert!(next.acquire(false).await.unwrap());
    assert_eq!(rows(&path), 1);

    // The expired holder cannot renew or delete the new owner's row.
    assert!(!crashed.acquired());
    assert!(!crashed.renew(None).await.unwrap());
    crashed.release().await.unwrap();
    assert!(!crashed.acquired());
    assert_eq!(rows(&path), 1);
    assert!(next.acquired());
}

#[tokio::test]
async fn renew_extends_only_the_owner_row() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("renew.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let owner = db.lock_with("heartbeat", options(5, None, 80)).unwrap();
    assert!(owner.acquire(false).await.unwrap());
    let other = db.lock("heartbeat").unwrap();
    assert!(!other.renew(Some(Duration::from_secs(4))).await.unwrap());
    assert!(owner.renew(Some(Duration::from_secs(4))).await.unwrap());

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!other.acquire(false).await.unwrap());
    assert_eq!(rows(&path), 1);
    other.release().await.unwrap();
    assert_eq!(rows(&path), 1);
    assert!(owner.acquired());
}

#[tokio::test]
async fn clear_deletes_every_row_and_flips_only_the_caller() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("clear.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let owner = db.lock("stuck").unwrap();
    assert!(owner.acquire(false).await.unwrap());
    let admin = db.lock("stuck").unwrap();
    assert!(admin.clear().await.unwrap());
    // 2.5 leaves the old handle's flag alone; it no longer has a row.
    assert!(owner.acquired());
    assert!(!admin.acquired());
    assert!(admin.acquire(false).await.unwrap());
    owner.release().await.unwrap();
    assert_eq!(rows(&path), 1);
    assert!(admin.acquired());
}

#[tokio::test]
async fn a_clear_while_waiting_reports_false() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("cleared.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let holder = db.lock("cleared").unwrap();
    assert!(holder.acquire(false).await.unwrap());
    let waiter = db.lock_with("cleared", options(5, None, 5_000)).unwrap();
    let task = tokio::spawn(async move { waiter.acquire(true).await });
    wait_rows(&path, 2).await;
    assert!(db.lock("cleared").unwrap().clear().await.unwrap());
    assert!(!task.await.unwrap().unwrap());
    holder.release().await.unwrap();
}

#[tokio::test]
async fn manager_names_and_internal_settings_are_ordinary_locks() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let public = db.lock("__lock__dict__prefs").unwrap();
    let internal = db
        .lock_with("__internal_lock__dict__prefs", options(5, Some(50), 5))
        .unwrap();
    assert!(public.acquire(false).await.unwrap());
    assert!(internal.acquire(false).await.unwrap());
    let second_public = db.lock("__lock__dict__prefs").unwrap();
    assert!(!second_public.acquire(false).await.unwrap());
    assert!(public.renew(Some(Duration::from_secs(2))).await.unwrap());
    public.release().await.unwrap();
    assert!(second_public.acquire(false).await.unwrap());
    second_public.release().await.unwrap();
    internal.release().await.unwrap();
}

#[tokio::test]
async fn an_empty_name_is_refused_before_any_row() {
    let db = Database::open(":memory:".into()).await.unwrap();
    assert!(matches!(db.lock(""), Err(Error::Invalid(_))));
}

#[tokio::test]
async fn a_transaction_scopes_its_lock_rows_and_refuses_a_blocking_wait() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("transaction.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();

    let transaction = db.transaction().await.unwrap();
    assert!(transaction.in_transaction().await.unwrap());
    let scoped = transaction.lock("scoped").unwrap();
    assert!(scoped.acquire(false).await.unwrap());
    assert!(scoped.acquired());
    assert!(scoped.renew(None).await.unwrap());
    scoped.release().await.unwrap();
    assert!(!scoped.acquired());
    transaction.finish(false).await.unwrap();

    // A rolled-back acquire leaves no row behind for the next transaction.
    let transaction = db.transaction().await.unwrap();
    let scoped = transaction.lock("rolled").unwrap();
    assert!(scoped.acquire(false).await.unwrap());
    transaction.finish(false).await.unwrap();
    assert_eq!(rows(&path), 0);

    // A blocking wait inside an open transaction would hold the writer; it is
    // refused after the first poll instead of deadlocking.
    let holder = db.lock("blocked").unwrap();
    assert!(holder.acquire(false).await.unwrap());
    let transaction = db.transaction().await.unwrap();
    let scoped = transaction
        .lock_with("blocked", options(5, None, 5_000))
        .unwrap();
    assert!(matches!(
        scoped.acquire(true).await,
        Err(Error::Invalid(message)) if message.contains("open transaction")
    ));
    transaction.finish(false).await.unwrap();
    assert_eq!(rows(&path), 1);
    holder.release().await.unwrap();
    assert_eq!(rows(&path), 0);
}

#[tokio::test]
async fn a_committed_transaction_keeps_the_row_and_the_same_handle_renews_and_releases() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("commit.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let transaction = db.transaction().await.unwrap();
    let scoped = transaction.lock("committed").unwrap();
    assert!(scoped.acquire(false).await.unwrap());
    transaction.finish(true).await.unwrap();
    assert_eq!(rows(&path), 1);
    let other = db.lock("committed").unwrap();
    assert!(!other.acquire(false).await.unwrap());

    // The transaction closed its borrowed session, but the row still belongs
    // to this waiter id. Renew and release must use the database fallback
    // instead of silently clearing the local flag.
    assert!(scoped.renew(None).await.unwrap());
    assert_eq!(rows(&path), 1);
    scoped.release().await.unwrap();
    assert!(!scoped.acquired());
    assert_eq!(rows(&path), 0);
}

#[tokio::test]
async fn acquire_outside_release_inside_a_committing_transaction() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("cross.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let lock = db.lock("cross").unwrap();
    assert!(lock.acquire(false).await.unwrap());

    let transaction = db.transaction().await.unwrap();
    lock.in_session(&transaction).unwrap();
    lock.release().await.unwrap();
    // The delete is uncommitted, so an independent reader still sees the row.
    assert_eq!(rows(&path), 1);
    transaction.finish(true).await.unwrap();
    assert_eq!(rows(&path), 0);
    assert!(!lock.acquired());
}

#[tokio::test]
async fn a_rolled_back_release_leaves_the_row_for_the_same_handle() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("release-rollback.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let lock = db.lock("rollback").unwrap();
    assert!(lock.acquire(false).await.unwrap());

    let transaction = db.transaction().await.unwrap();
    lock.in_session(&transaction).unwrap();
    lock.release().await.unwrap();
    assert_eq!(rows(&path), 1);
    transaction.finish(false).await.unwrap();

    // The release rolled back with its transaction. The handle's local flag is
    // clear, but the row is still its own and a second release must delete it.
    assert_eq!(rows(&path), 1);
    lock.release().await.unwrap();
    assert_eq!(rows(&path), 0);
}

#[tokio::test]
async fn a_rolled_back_acquire_reclaims_the_same_identity() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("acquire-rollback.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let transaction = db.transaction().await.unwrap();
    let scoped = transaction.lock("reclaim").unwrap();
    assert!(scoped.acquire(false).await.unwrap());
    transaction.finish(false).await.unwrap();
    assert_eq!(rows(&path), 0);

    // The flag survived the rollback, so a blind reentrant return would lie.
    assert!(scoped.acquire(false).await.unwrap());
    assert_eq!(rows(&path), 1);
    scoped.release().await.unwrap();
    assert_eq!(rows(&path), 0);
}

#[tokio::test]
async fn a_public_rescope_keeps_the_owner_and_refuses_another_database() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("rescope.db");
    let other_path = directory.path().join("other.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let other = Database::open(other_path.to_string_lossy().into_owned())
        .await
        .unwrap();

    // Acquire inside the transaction, commit, then renew and release outside
    // it under the same waiter id.
    let lock = db.lock("rescope").unwrap();
    let transaction = db.transaction().await.unwrap();
    lock.in_session(&transaction).unwrap();
    assert!(lock.acquire(false).await.unwrap());
    transaction.finish(true).await.unwrap();
    assert_eq!(rows(&path), 1);
    assert!(lock.renew(None).await.unwrap());
    lock.in_database(&db).unwrap();
    lock.release().await.unwrap();
    assert_eq!(rows(&path), 0);

    // Another database, even on the same file, does not own this row.
    let twin = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let foreign = other.transaction().await.unwrap();
    assert!(matches!(
        lock.in_session(&foreign),
        Err(Error::Invalid(message)) if message.contains("another database")
    ));
    foreign.finish(false).await.unwrap();
    assert!(matches!(
        lock.in_database(&twin),
        Err(Error::Invalid(message)) if message.contains("another database")
    ));

    // A re-scope while an operation is in flight is refused, so the scope a
    // wait started with cannot move under it.
    let holder = db.lock("busy").unwrap();
    assert!(holder.acquire(false).await.unwrap());
    let waiter = db.lock_with("busy", options(5, None, 5_000)).unwrap();
    let waiting = {
        let waiter = waiter.clone();
        tokio::spawn(async move { waiter.acquire(true).await })
    };
    wait_rows(&path, 2).await;
    assert!(matches!(
        waiter.in_database(&db),
        Err(Error::Invalid(message)) if message.contains("busy")
    ));
    holder.release().await.unwrap();
    assert!(waiting.await.unwrap().unwrap());
    waiter.release().await.unwrap();
    assert_eq!(rows(&path), 0);
}

#[tokio::test]
async fn a_dropped_acquire_removes_its_waiter() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("cancel.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let holder = db.lock("cancel").unwrap();
    assert!(holder.acquire(false).await.unwrap());

    let waiter = db.lock_with("cancel", options(5, None, 5_000)).unwrap();
    let mut pending = Box::pin(waiter.acquire(true));
    tokio::select! {
        result = &mut pending => panic!("acquire completed while held: {result:?}"),
        _ = tokio::time::sleep(Duration::from_millis(80)) => {}
    }
    drop(pending);
    wait_rows(&path, 1).await;
    assert_eq!(rows(&path), 1);
    holder.release().await.unwrap();
    assert!(waiter.acquire(false).await.unwrap());
}

#[test]
fn jitter_stays_within_ten_percent_of_the_interval() {
    for _ in 0..41 {
        let slept = jitter(Duration::from_millis(100));
        assert!(slept >= Duration::from_millis(90));
        assert!(slept <= Duration::from_millis(110));
    }
    assert_eq!(jitter(Duration::ZERO), Duration::ZERO);
}

#[test]
fn probe_reports_front_missing_and_waiting_with_expiry() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE __beaver_lock_waiters__(
               lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL,
               requested_at REAL NOT NULL, expires_at REAL NOT NULL,
               PRIMARY KEY (lock_name, requested_at));",
        )
        .unwrap();
    assert!(matches!(probe(&connection, "x", "a").unwrap(), Probe::Gone));

    insert(&connection, "x", "a", 10.0, f64::MAX).unwrap();
    insert(&connection, "x", "b", 11.0, f64::MAX).unwrap();
    assert!(matches!(
        probe(&connection, "x", "a").unwrap(),
        Probe::Front(_)
    ));
    assert!(matches!(
        probe(&connection, "x", "b").unwrap(),
        Probe::Waiting
    ));

    // An expired front row is deleted before the front is selected.
    connection
        .execute(
            "UPDATE __beaver_lock_waiters__ SET expires_at=0 WHERE waiter_id='a'",
            [],
        )
        .unwrap();
    assert!(matches!(
        probe(&connection, "x", "b").unwrap(),
        Probe::Front(_)
    ));
    assert!(matches!(probe(&connection, "x", "a").unwrap(), Probe::Gone));
}

#[test]
fn a_primary_key_collision_is_nudged_and_a_trigger_is_loud() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE __beaver_lock_waiters__(
               lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL,
               requested_at REAL NOT NULL, expires_at REAL NOT NULL,
               PRIMARY KEY (lock_name, requested_at));",
        )
        .unwrap();
    insert(&connection, "x", "a", 1.0, 2.0).unwrap();
    // Same stamp, different handle: the released primary key would refuse it.
    insert(&connection, "x", "b", 1.0, 2.0).unwrap();
    let count: i64 = connection
        .query_row("SELECT count(*) FROM __beaver_lock_waiters__", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 2);

    connection
        .execute_batch(
            "CREATE TRIGGER drop_lock BEFORE INSERT ON __beaver_lock_waiters__
             BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
    let error = insert(&connection, "x", "c", 3.0, 4.0).unwrap_err();
    assert!(matches!(
        &error,
        Error::Invalid(message) if message == "lock waiter was not inserted"
    ));

    let error = insert(&Connection::open_in_memory().unwrap(), "x", "d", 1.0, 2.0).unwrap_err();
    assert!(matches!(error, Error::Sql(_)));

    // A non-constraint failure reaches the guard's false side directly.
    let operational = Connection::open_in_memory().unwrap();
    operational
        .execute_batch(
            "CREATE TABLE __beaver_lock_waiters__(
               lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL,
               requested_at REAL NOT NULL, expires_at REAL NOT NULL,
               PRIMARY KEY (lock_name, requested_at));
             CREATE TRIGGER boom BEFORE INSERT ON __beaver_lock_waiters__
               BEGIN SELECT abs(-9223372036854775808); END;",
        )
        .unwrap();
    let error = insert(&operational, "x", "e", 1.0, 2.0).unwrap_err();
    assert!(matches!(error, Error::Sql(_)));
}

#[test]
fn a_fourth_collision_is_returned_instead_of_looping_forever() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE __beaver_lock_waiters__(
               lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL,
               requested_at REAL NOT NULL, expires_at REAL NOT NULL,
               PRIMARY KEY (lock_name, requested_at));",
        )
        .unwrap();
    // Fill the three stamps the nudge would try, so all four attempts collide.
    for (index, handle) in ["a", "b", "c", "d"].iter().enumerate() {
        let stamp = f64::from_bits(1.0f64.to_bits().wrapping_add(index as u64));
        connection
            .execute(
                "INSERT INTO __beaver_lock_waiters__ VALUES ('x', ?, ?, 2.0)",
                rusqlite::params![handle, stamp],
            )
            .unwrap();
    }
    let error = insert(&connection, "x", "e", 1.0, 2.0).unwrap_err();
    assert!(matches!(error, Error::Sql(_)));
}

#[test]
fn dropping_an_armed_registration_outside_a_runtime_is_silent() {
    use crate::operation::Owner;
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let db = runtime.block_on(Database::open(":memory:".into())).unwrap();
    let lock = db.lock("drop").unwrap();
    drop(runtime);
    let mut registration = Registration::new(Owner::Database(db.clone()), "drop", "probe");
    registration.disarm();
    drop(registration);
    drop(Registration::new(
        Owner::Database(db.clone()),
        "drop",
        "probe",
    ));
    assert!(!lock.acquired());
}

#[test]
fn the_schema_is_created_and_foreign_shapes_are_refused() {
    let connection = Connection::open_in_memory().unwrap();
    assert!(lock_schema::initialize(&connection, true).unwrap());
    assert!(lock_schema::initialize(&connection, true).unwrap());

    // A second connection without the table is a read-only miss.
    let missing = Connection::open_in_memory().unwrap();
    assert!(!lock_schema::initialize(&missing, false).unwrap());

    // A view is not the released table.
    let view = Connection::open_in_memory().unwrap();
    view.execute_batch("CREATE VIEW __beaver_lock_waiters__ AS SELECT 1 AS x;")
        .unwrap();
    assert!(matches!(
        lock_schema::initialize(&view, true),
        Err(Error::UnsupportedSchema(message)) if message.contains("expected a table")
    ));

    for sql in [
        "CREATE TABLE __beaver_lock_waiters__(lock_name TEXT NOT NULL);",
        "CREATE TABLE __beaver_lock_waiters__(
           lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL,
           requested_at REAL NOT NULL, expires_at REAL NOT NULL,
           PRIMARY KEY (lock_name, waiter_id));",
        "CREATE TABLE __beaver_lock_waiters__(
           lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL,
           requested_at REAL NOT NULL, expires_at REAL NOT NULL,
           PRIMARY KEY (lock_name, requested_at));
         CREATE TRIGGER t AFTER INSERT ON __beaver_lock_waiters__
           BEGIN SELECT 1; END;",
        "CREATE TABLE __beaver_lock_waiters__(
           lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL,
           requested_at REAL NOT NULL, expires_at REAL NOT NULL,
           PRIMARY KEY (lock_name, requested_at));
         CREATE INDEX idx_lock_expires ON __beaver_lock_waiters__(lock_name, waiter_id);",
        "CREATE TABLE __beaver_lock_waiters__(
           lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL,
           requested_at REAL NOT NULL, expires_at REAL NOT NULL,
           PRIMARY KEY (lock_name, requested_at));
         CREATE INDEX idx_lock_expires ON __beaver_lock_waiters__(lock_name, expires_at);
         CREATE INDEX idx_lock_waiter_id
           ON __beaver_lock_waiters__(lock_name, waiter_id) WHERE waiter_id IS NOT NULL;",
        "CREATE TABLE __beaver_lock_waiters__(
           lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL,
           requested_at REAL NOT NULL, expires_at REAL NOT NULL, extra TEXT,
           PRIMARY KEY (lock_name, requested_at));",
    ] {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(sql).unwrap();
        assert!(
            lock_schema::initialize(&connection, true).is_err(),
            "accepted: {sql}"
        );
    }

    // A table with the right columns but the wrong key reaches the key check.
    let wrong_key = Connection::open_in_memory().unwrap();
    wrong_key
        .execute_batch(
            "CREATE TABLE __beaver_lock_waiters__(
               lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL,
               requested_at REAL NOT NULL, expires_at REAL NOT NULL,
               PRIMARY KEY (lock_name, waiter_id));",
        )
        .unwrap();
    assert!(matches!(
        lock_schema::initialize(&wrong_key, true),
        Err(Error::UnsupportedSchema(message)) if message.contains("primary key")
    ));

    // An index row that is not an index is refused too.
    let named_table = Connection::open_in_memory().unwrap();
    named_table
        .execute_batch(
            "CREATE TABLE __beaver_lock_waiters__(
               lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL,
               requested_at REAL NOT NULL, expires_at REAL NOT NULL,
               PRIMARY KEY (lock_name, requested_at));
             CREATE TABLE idx_lock_expires(x);",
        )
        .unwrap();
    assert!(matches!(
        lock_schema::initialize(&named_table, true),
        Err(Error::UnsupportedSchema(message)) if message.contains("expected an index")
    ));
}

#[test]
fn a_missing_index_is_repaired_only_when_writing() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE __beaver_lock_waiters__(
               lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL,
               requested_at REAL NOT NULL, expires_at REAL NOT NULL,
               PRIMARY KEY (lock_name, requested_at));",
        )
        .unwrap();
    assert!(!lock_schema::initialize(&connection, false).unwrap());
    assert!(lock_schema::initialize(&connection, true).unwrap());
    let indexes: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_schema
             WHERE type='index' AND name IN ('idx_lock_expires','idx_lock_waiter_id')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(indexes, 2);
}

/// One test for both sides of a file whose lock storage went missing: a
/// read-only caller must refuse to write it and a writable native open must
/// recreate the table and both indexes. The integration file used to repeat
/// the upgrade half; every assertion lives here now.
#[test]
fn missing_lock_storage_is_refused_read_only_and_upgraded_on_a_native_open() {
    fn indexes(connection: &Connection) -> i64 {
        connection
            .query_row(
                "SELECT count(*) FROM sqlite_schema
                 WHERE type='index' AND name IN ('idx_lock_expires','idx_lock_waiter_id')",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn named_rows(connection: &Connection, name: &str) -> i64 {
        connection
            .query_row(
                "SELECT count(*) FROM __beaver_lock_waiters__ WHERE lock_name=?",
                [name],
                |row| row.get(0),
            )
            .unwrap()
    }

    let file = NamedTempFile::new().unwrap();
    let path = file.path().display().to_string();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let db = Database::open(path.clone()).await.unwrap();
        let lock = db.lock("upgrade").unwrap();
        assert!(lock.acquire(false).await.unwrap());
        lock.release().await.unwrap();
    });

    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "DROP INDEX idx_lock_expires;
             DROP INDEX idx_lock_waiter_id;",
        )
        .unwrap();
    // Missing indexes alone: read-only leaves them off, writing restores both.
    assert!(!lock_schema::initialize(&connection, false).unwrap());
    assert!(lock_schema::initialize(&connection, true).unwrap());
    assert_eq!(indexes(&connection), 2);

    // A 3.0 file from before locks landed: every other manager is present and
    // only the lock storage is missing.
    connection
        .execute_batch(
            "DROP INDEX idx_lock_expires;
             DROP INDEX idx_lock_waiter_id;
             DROP TABLE __beaver_lock_waiters__;",
        )
        .unwrap();
    assert!(!lock_schema::initialize(&connection, false).unwrap());
    // Every earlier manager is present, so the chain reaches the lock module.
    assert!(!crate::initialize(&connection, false).unwrap());
    let tables: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_schema
             WHERE type='table' AND name='__beaver_lock_waiters__'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0, "the read-only pass wrote lock storage");
    drop(connection);

    // The writable native open recreates the table and both indexes, and the
    // lock works against the upgraded file.
    runtime.block_on(async {
        let db = Database::open(path.clone()).await.unwrap();
        let lock = db.lock("upgrade").unwrap();
        assert!(lock.acquire(false).await.unwrap());
        let held = Connection::open(&path).unwrap();
        assert_eq!(named_rows(&held, "upgrade"), 1);
        drop(held);
        lock.release().await.unwrap();
        let released = Connection::open(&path).unwrap();
        assert_eq!(named_rows(&released, "upgrade"), 0);
    });
    let connection = Connection::open(&path).unwrap();
    assert_eq!(indexes(&connection), 2);
}

#[tokio::test]
async fn a_poll_that_fails_removes_its_row_and_reports_the_error() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("poll-error.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let holder = db.lock("poll-error").unwrap();
    assert!(holder.acquire(false).await.unwrap());

    let waiter = Arc::new(
        db.lock_with("poll-error", options(5, Some(5_000), 5_000))
            .unwrap(),
    );
    let waiting = {
        let waiter = waiter.clone();
        tokio::spawn(async move { waiter.acquire(true).await })
    };
    wait_rows(&path, 2).await;

    // The first claim already inserted the row. Denying reads now makes every
    // later poll fail, which is the one way out of the wait loop with an error.
    db.connection
        .lock()
        .await
        .authorizer(Some(
            deny_lock_reads as fn(AuthContext<'_>) -> Authorization,
        ))
        .unwrap();
    let error = waiting.await.unwrap().unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
    // The authorizer also refuses the cleanup delete, so the row survives the
    // failed wait and the same handle must still be able to release it.
    assert_eq!(rows(&path), 2);
    assert!(!waiter.acquired());
    db.connection
        .lock()
        .await
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();

    holder.release().await.unwrap();
    waiter.release().await.unwrap();
    assert_eq!(rows(&path), 0);
    assert!(waiter.acquire(false).await.unwrap());
    waiter.release().await.unwrap();
}

fn deny_lock_reads(context: AuthContext<'_>) -> Authorization {
    match context.action {
        AuthAction::Read { table_name, .. } if table_name == "__beaver_lock_waiters__" => {
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }
}

#[tokio::test]
async fn a_busy_writer_turns_into_a_lock_timeout_without_a_row() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("busy.db");
    let db = Database::open_with_timeout(
        path.to_string_lossy().into_owned(),
        Duration::from_millis(50),
    )
    .await
    .unwrap();
    // Open the file once through the engine so both sides know the schema.
    let holder = db.lock("busy").unwrap();
    assert!(holder.acquire(false).await.unwrap());
    holder.release().await.unwrap();

    let raw = Connection::open(&path).unwrap();
    raw.busy_timeout(Duration::from_secs(10)).unwrap();
    raw.execute_batch("BEGIN IMMEDIATE").unwrap();
    let lock = db
        .lock_with(
            "busy",
            LockOptions {
                timeout: Some(Duration::from_millis(20)),
                ..LockOptions::default()
            },
        )
        .unwrap();
    assert!(matches!(lock.acquire(false).await, Err(Error::LockTimeout)));
    raw.execute_batch("ROLLBACK").unwrap();
    assert_eq!(rows(&path), 0);
}

#[tokio::test]
async fn lease_ttl_starts_after_waiting_for_the_sqlite_writer() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("delayed-grant.db");
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "CREATE TABLE lease_trace (requested_at REAL, expires_at REAL);
         CREATE TRIGGER trace_candidate AFTER INSERT ON __beaver_lock_waiters__
         BEGIN INSERT INTO lease_trace VALUES (NEW.requested_at, NEW.expires_at); END;
         CREATE TRIGGER trace_grant AFTER UPDATE ON __beaver_lock_waiters__
         BEGIN INSERT INTO lease_trace VALUES (NEW.requested_at, NEW.expires_at); END;
         BEGIN IMMEDIATE",
    )
    .unwrap();
    let lock = db.lock_with("delayed", options(5, None, 20)).unwrap();
    let pending = {
        let lock = lock.clone();
        tokio::spawn(async move { lock.acquire(true).await })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!pending.is_finished());
    let releasing_writer = super::now().unwrap();
    raw.execute_batch("COMMIT").unwrap();
    let acquired = pending.await.unwrap().unwrap();
    let (requested, granted_until): (f64, f64) = raw
        .query_row(
            "SELECT min(requested_at), max(expires_at) FROM lease_trace",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(requested >= releasing_writer);
    assert!(granted_until - requested >= 0.019_999);
    // Slow instrumented workers can lose a 20 ms lease after a valid grant.
    // In that case the acquire must return false and leave no waiter behind.
    if acquired {
        lock.release().await.unwrap();
    } else {
        assert!(super::now().unwrap() >= granted_until);
        assert!(!lock.acquired());
        assert_eq!(rows(&path), 0);
    }
}

#[tokio::test]
async fn waiting_for_the_sqlite_writer_consumes_the_contended_wait_deadline() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("delayed-wait.db");
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    let holder = db.lock("delayed").unwrap();
    assert!(holder.acquire(false).await.unwrap());
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch("BEGIN IMMEDIATE").unwrap();
    let lock = db.lock_with("delayed", options(5, Some(30), 20)).unwrap();
    let pending = {
        let lock = lock.clone();
        tokio::spawn(async move { lock.acquire(true).await })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!pending.is_finished());
    raw.execute_batch("COMMIT").unwrap();
    assert!(!pending.await.unwrap().unwrap());
    assert!(!lock.acquired());
    assert_eq!(rows(&path), 1);
    holder.release().await.unwrap();

    // If SQLite reports BUSY without consulting the callback, the outer
    // acquisition loop still retries before exposing the writer lease.
    db.connection
        .lock()
        .await
        .busy_timeout(Duration::ZERO)
        .unwrap();
    raw.execute_batch("BEGIN IMMEDIATE").unwrap();
    let pending = {
        let db = db.clone();
        tokio::spawn(async move { db.transaction().await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!pending.is_finished());
    raw.execute_batch("ROLLBACK").unwrap();
    pending.await.unwrap().unwrap().finish(false).await.unwrap();

    // The policy must deny retries after its deadline and outside the
    // operation's blocking call, including after a worker is reused.
    let cancellation = crate::Cancellation::new();
    let wait = crate::LockWait {
        start: crate::Instant::now() - Duration::from_secs(2),
        timeout: Some(Duration::from_secs(1)),
        cancelled: cancellation.flag(),
    };
    assert!(matches!(wait.check_acquisition(), Err(Error::LockTimeout)));
    assert!(matches!(wait.retry().await, Err(Error::LockTimeout)));
    wait.run(|| Ok(())).unwrap();
    assert!(!crate::sqlite_busy(0));
}

#[tokio::test]
async fn expired_lookup_waits_for_an_independent_rust_holder_and_keeps_a_replacement() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("expired-lookup.db");
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    let peer = Database::open(path.to_str().unwrap().into()).await.unwrap();
    let dict = db.dict("shared");
    let raw = Connection::open(&path).unwrap();
    dict.set("key", serde_json::json!(1), None).await.unwrap();
    raw.execute("UPDATE __beaver_dicts__ SET expires_at=1", [])
        .unwrap();
    let holder = peer.lock("__internal_lock__dict__shared").unwrap();
    assert!(holder.acquire(false).await.unwrap());
    let pending = {
        let dict = dict.clone();
        tokio::spawn(async move { dict.get("key").await })
    };
    wait_rows(&path, 2).await;
    raw.execute(
        "UPDATE __beaver_dicts__ SET value='2' WHERE dict_name='shared'",
        [],
    )
    .unwrap();
    holder.release().await.unwrap();
    assert!(matches!(pending.await.unwrap(), Err(Error::Missing(_))));
    assert_eq!(
        raw.query_row(
            "SELECT value FROM __beaver_dicts__ WHERE dict_name='shared'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "2"
    );
    assert_eq!(rows(&path), 0);
}

#[tokio::test]
async fn native_writers_queue_in_order_behind_an_independent_client() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("manager-fifo.db");
    let path_str = path.to_str().unwrap();
    let db = Database::open(path_str.into()).await.unwrap();
    let first = Database::open(path_str.into()).await.unwrap();
    let second = Database::open(path_str.into()).await.unwrap();
    let holder = db.lock("__internal_lock__list__fifo").unwrap();
    assert!(holder.acquire(false).await.unwrap());
    let one = tokio::spawn(async move { first.list("fifo").push(serde_json::json!(1)).await });
    wait_rows(&path, 2).await;
    let two = tokio::spawn(async move { second.list("fifo").push(serde_json::json!(2)).await });
    wait_rows(&path, 3).await;
    assert_eq!(db.list("fifo").count().await.unwrap(), 0);
    holder.release().await.unwrap();
    one.await.unwrap().unwrap();
    two.await.unwrap().unwrap();
    assert_eq!(db.list("fifo").get(0).await.unwrap(), serde_json::json!(1));
    assert_eq!(db.list("fifo").get(1).await.unwrap(), serde_json::json!(2));
    assert_eq!(rows(&path), 0);
}

#[tokio::test]
async fn expired_in_contended_transaction_leaves_both_rows_intact() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("expired-transaction.db");
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    db.dict("shared")
        .set("key", serde_json::json!(1), None)
        .await
        .unwrap();
    let raw = Connection::open(&path).unwrap();
    raw.execute("UPDATE __beaver_dicts__ SET expires_at=1", [])
        .unwrap();
    let holder = db.lock("__internal_lock__dict__shared").unwrap();
    assert!(holder.acquire(false).await.unwrap());
    let tx = db.session(Some(true)).await.unwrap();
    assert!(matches!(
        tx.dict("shared").get("key").await,
        Err(Error::Invalid(_))
    ));
    tx.finish(true).await.unwrap();
    assert_eq!(
        raw.query_row("SELECT count(*) FROM __beaver_dicts__", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(rows(&path), 1);
    holder.release().await.unwrap();
    assert!(matches!(
        db.dict("shared").get("key").await,
        Err(Error::Missing(_))
    ));
    assert_eq!(db.dict("shared").count().await.unwrap(), 0);
}

#[tokio::test]
async fn expired_pop_rechecks_the_existing_internal_lease() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("held-cleanup.db");
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    let dict = db.dict("shared");
    dict.set("key", serde_json::json!(1), None).await.unwrap();
    let raw = Connection::open(&path).unwrap();
    raw.execute("UPDATE __beaver_dicts__ SET expires_at=1", [])
        .unwrap();
    let wrong = db.lock("wrong").unwrap();
    let holder = db.lock("__internal_lock__dict__shared").unwrap();
    assert!(holder.acquire(false).await.unwrap());
    let tx = db.session(Some(true)).await.unwrap();
    let scoped = tx.dict("shared");
    assert!(matches!(
        scoped.get_under_lock("key", wrong).await,
        Err(Error::LockTimeout)
    ));
    assert!(matches!(
        scoped.get_under_lock("key", holder.clone()).await,
        Err(Error::Missing(_))
    ));
    assert_eq!(scoped.count().await.unwrap(), 0);
    tx.finish(false).await.unwrap();
    holder.release().await.unwrap();
    assert!(matches!(
        dict.get_under_lock("key", holder).await,
        Err(Error::LockTimeout)
    ));
    assert_eq!(dict.count().await.unwrap(), 1);
}

#[tokio::test]
async fn an_internal_writer_abandons_a_timed_out_or_cleared_waiter() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("lost-internal-waiter.db");
    let path_str = path.to_str().unwrap();
    let db = Database::open(path_str.into()).await.unwrap();
    let holder = db.lock("__internal_lock__dict__shared").unwrap();
    assert!(holder.acquire(false).await.unwrap());
    let probe = Database::open_with_timeout(path_str.into(), Duration::ZERO)
        .await
        .unwrap();
    let failed = probe
        .dict("shared")
        .set("key", serde_json::json!(0), None)
        .await;
    assert!(matches!(failed, Err(Error::LockTimeout)));
    assert_eq!(rows(&path), 1);

    let raw = Connection::open(&path).unwrap();
    raw.busy_timeout(Duration::from_secs(2)).unwrap();
    let dict = db.dict("shared");
    let cleared = {
        let dict = dict.clone();
        tokio::spawn(async move { dict.set("key", serde_json::json!(1), None).await })
    };
    wait_rows(&path, 2).await;
    raw.execute(
        "DELETE FROM __beaver_lock_waiters__ WHERE waiter_id<>?",
        [&holder.waiter_id],
    )
    .unwrap();
    assert!(matches!(cleared.await.unwrap(), Err(Error::LockTimeout)));

    let elapsed = Instant::now();
    assert!(matches!(
        dict.set("key", serde_json::json!(2), None).await,
        Err(Error::LockTimeout)
    ));
    assert!(elapsed.elapsed() >= Duration::from_secs(5));
    assert_eq!(dict.count().await.unwrap(), 0);
    assert_eq!(rows(&path), 1);
    holder.release().await.unwrap();
}

#[tokio::test]
async fn invalidated_grants_are_never_reported_as_owned() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("invalidated-grant.db");
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    let raw = Connection::open(&path).unwrap();
    let acquired = db.lock("grant").unwrap();
    assert!(acquired.acquire(false).await.unwrap());
    raw.execute_batch(
        "CREATE TRIGGER invalidate_grant AFTER UPDATE ON __beaver_lock_waiters__
         BEGIN DELETE FROM __beaver_lock_waiters__ WHERE waiter_id=NEW.waiter_id; END;",
    )
    .unwrap();
    assert!(!acquired.renew(None).await.unwrap());
    assert!(!acquired.acquired());
    assert!(!acquired.acquire(false).await.unwrap());
    assert!(!acquired.acquired());
    assert_eq!(rows(&path), 0);
}

#[tokio::test]
async fn failed_waiter_inserts_do_not_run_the_mutation() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("reject-waiter.db");
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    let holder = db.lock("__internal_lock__dict__shared").unwrap();
    assert!(holder.acquire(false).await.unwrap());
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER reject_waiter BEFORE INSERT ON __beaver_lock_waiters__
         BEGIN SELECT RAISE(ABORT,'reject waiter'); END;",
    )
    .unwrap();
    assert!(db.lock("public").unwrap().acquire(false).await.is_err());
    assert!(
        db.dict("shared")
            .set("key", serde_json::json!(1), None)
            .await
            .is_err()
    );
    assert_eq!(db.dict("shared").count().await.unwrap(), 0);
    assert_eq!(rows(&path), 1);
    holder.release().await.unwrap();
}

#[tokio::test]
async fn absent_lock_or_dictionary_tables_stop_the_mutation() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("no-table.db");
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch("DROP TABLE __beaver_dicts__").unwrap();
    let dict = db.dict("shared");
    assert!(dict.set("key", serde_json::json!(1), None).await.is_err());
    raw.execute_batch("DROP TABLE __beaver_lock_waiters__")
        .unwrap();
    assert!(dict.set("key", serde_json::json!(1), None).await.is_err());
}
