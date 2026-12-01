use beaver_dict::{Database, Error, LockOptions};
use rusqlite::{Connection, types::ValueRef};
use std::{
    path::{Path, PathBuf},
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

async fn open(path: &Path) -> Database {
    Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap()
}

fn unrelated(path: &Path) -> Vec<(String, Vec<Vec<String>>)> {
    let connection = Connection::open(path).unwrap();
    connection.busy_timeout(Duration::from_secs(10)).unwrap();
    let mut tables = Vec::new();
    for table in ["__beaver_dicts__", "__beaver_lists__", "__beaver_logs__"] {
        let mut statement = connection
            .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
            .unwrap();
        let columns = statement.column_count();
        let rows = statement
            .query_map([], |row| {
                let mut fields = Vec::with_capacity(columns);
                for index in 0..columns {
                    fields.push(match row.get_ref(index)? {
                        ValueRef::Null => "null".into(),
                        ValueRef::Integer(value) => value.to_string(),
                        ValueRef::Real(value) => format!("{value:?}"),
                        ValueRef::Text(value) => format!("{:?}", String::from_utf8_lossy(value)),
                        ValueRef::Blob(value) => format!("{value:?}"),
                    });
                }
                Ok(fields)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        tables.push((table.to_owned(), rows));
    }
    tables
}

fn lock_rows(path: &Path) -> i64 {
    let connection = Connection::open(path).unwrap();
    connection
        .query_row("SELECT count(*) FROM __beaver_lock_waiters__", [], |row| {
            row.get(0)
        })
        .unwrap()
}

fn named_rows(path: &Path, name: &str) -> i64 {
    let connection = Connection::open(path).unwrap();
    connection
        .query_row(
            "SELECT count(*) FROM __beaver_lock_waiters__ WHERE lock_name=?",
            [name],
            |row| row.get(0),
        )
        .unwrap()
}

fn wait_for(path: &Path) {
    let start = Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the reference did not reach {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn reference(python: &Path, path: &Path, phase: &str) {
    let output = Command::new(python)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/lock_exchange_25.py"
        ))
        .arg(phase)
        .arg(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "2.5 {} failed:\n{}\n{}",
        phase,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn reference_background(python: &Path, path: &Path, phase: &str, ready: &Path, go: &Path) -> Child {
    Command::new(python)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/lock_exchange_25.py"
        ))
        .arg(phase)
        .arg(path)
        .arg(ready)
        .arg(go)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

#[tokio::test]
async fn two_engines_on_one_file_exclude_each_other() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("two.db");
    let first = open(&path).await;
    let second = open(&path).await;
    let one = first.lock("shared").unwrap();
    let two = second.lock("shared").unwrap();

    assert!(one.acquire(false).await.unwrap());
    assert!(!two.acquire(false).await.unwrap());
    assert_eq!(lock_rows(&path), 1);
    one.release().await.unwrap();
    assert!(two.acquire(false).await.unwrap());
    assert_eq!(lock_rows(&path), 1);
    two.release().await.unwrap();
    assert_eq!(lock_rows(&path), 0);
}

#[tokio::test]
async fn a_short_lease_expires_for_a_second_connection() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("lease.db");
    let first = open(&path).await;
    let second = open(&path).await;
    let crashed = first
        .lock_with(
            "lease",
            LockOptions {
                lock_ttl: Duration::from_millis(80),
                ..LockOptions::default()
            },
        )
        .unwrap();
    assert!(crashed.acquire(false).await.unwrap());
    tokio::time::sleep(Duration::from_millis(150)).await;
    let next = second
        .lock_with(
            "lease",
            LockOptions {
                timeout: Some(Duration::from_secs(5)),
                ..LockOptions::default()
            },
        )
        .unwrap();
    assert!(next.acquire(true).await.unwrap());
    assert_eq!(lock_rows(&path), 1);
    next.release().await.unwrap();
}

#[tokio::test]
async fn a_transaction_rolls_back_its_lock_row() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("transaction.db");
    let db = open(&path).await;
    let holder = db.lock("scoped").unwrap();
    let transaction = db.transaction().await.unwrap();
    assert!(
        transaction
            .lock("scoped")
            .unwrap()
            .acquire(false)
            .await
            .unwrap()
    );
    transaction.finish(false).await.unwrap();
    assert_eq!(lock_rows(&path), 0);
    assert!(holder.acquire(false).await.unwrap());
    holder.release().await.unwrap();
}

#[tokio::test]
async fn a_missing_table_is_created_on_open() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("fresh.db");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("PRAGMA user_version=1; CREATE TABLE __beaver_dicts__(dict_name TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, expires_at REAL, PRIMARY KEY(dict_name,key));")
        .unwrap();
    drop(connection);
    let db = open(&path).await;
    let lock = db.lock("made").unwrap();
    assert!(lock.acquire(false).await.unwrap());
    lock.release().await.unwrap();
    let connection = Connection::open(&path).unwrap();
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name='__beaver_lock_waiters__'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn a_public_handle_keeps_one_owner_across_scopes_and_refuses_a_foreign_database() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("rescope.db");
    let other_path = directory.path().join("other.db");
    let db = open(&path).await;
    let other = open(&other_path).await;

    // The external caller can move a handle into a transaction and back
    // without losing the row or minting a second owner.
    let lock = db.lock("external").unwrap();
    let transaction = db.transaction().await.unwrap();
    lock.in_session(&transaction).unwrap();
    assert!(lock.acquire(false).await.unwrap());
    transaction.finish(true).await.unwrap();
    assert_eq!(named_rows(&path, "external"), 1);
    assert!(lock.renew(None).await.unwrap());
    lock.in_database(&db).unwrap();
    lock.release().await.unwrap();
    assert_eq!(named_rows(&path, "external"), 0);

    // A session from another database is refused before any row moves.
    let transaction = other.transaction().await.unwrap();
    assert!(matches!(
        lock.in_session(&transaction),
        Err(Error::Invalid(message)) if message.contains("another database")
    ));
    transaction.finish(false).await.unwrap();
    assert!(matches!(
        lock.in_database(&other),
        Err(Error::Invalid(message)) if message.contains("another database")
    ));

    // The same file opened twice is still two databases: each open owns its
    // own connection, so a handle cannot jump between them.
    let twin = open(&path).await;
    assert!(matches!(lock.in_database(&twin), Err(Error::Invalid(_))));

    // A re-scope during a wait is refused instead of moving the wait.
    let holder = db.lock("busy").unwrap();
    assert!(holder.acquire(false).await.unwrap());
    let waiter = db
        .lock_with(
            "busy",
            LockOptions {
                timeout: Some(Duration::from_secs(5)),
                poll_interval: Duration::from_millis(5),
                ..LockOptions::default()
            },
        )
        .unwrap();
    let waiting = {
        let waiter = waiter.clone();
        tokio::spawn(async move { waiter.acquire(true).await })
    };
    let start = Instant::now();
    while named_rows(&path, "busy") != 2 {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "waiter never joined"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(matches!(
        waiter.in_database(&db),
        Err(Error::Invalid(message)) if message.contains("busy")
    ));
    holder.release().await.unwrap();
    assert!(waiting.await.unwrap().unwrap());
    waiter.release().await.unwrap();
    assert_eq!(named_rows(&path, "busy"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires REFERENCE_PYTHON with beaver-db==2.5.0"]
async fn installed_25_lock_exchange_both_directions() {
    let python = std::env::var_os("REFERENCE_PYTHON").expect("set REFERENCE_PYTHON");
    let python = PathBuf::from(python);
    let directory = tempdir().unwrap();
    let path = directory.path().join("exchange.db");
    let ready = directory.path().join("ready");
    let go = directory.path().join("go");

    reference(&python, &path, "write");
    let before = unrelated(&path);
    assert_eq!(before.iter().map(|(_, rows)| rows.len()).sum::<usize>(), 4);

    // The 2.5 holder died without releasing; Rust waits out the lease.
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Direction one: 2.5 holds, Rust cannot, then 2.5 releases and Rust takes.
    let child = reference_background(&python, &path, "hold", &ready, &go);
    wait_for(&ready);
    let db = open(&path).await;
    let challenger = db.lock("shared").unwrap();
    assert!(!challenger.acquire(false).await.unwrap());
    assert!(!challenger.renew(None).await.unwrap());
    assert_eq!(named_rows(&path, "shared"), 1);
    std::fs::write(&go, []).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "2.5 hold failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        challenger
            .acquire_with(
                LockOptions {
                    timeout: Some(Duration::from_secs(5)),
                    ..LockOptions::default()
                },
                true
            )
            .await
            .unwrap()
    );
    challenger.release().await.unwrap();
    assert_eq!(named_rows(&path, "shared"), 0);
    assert_eq!(unrelated(&path), before, "2.5 changed an unrelated table");

    // Direction two: Rust holds, 2.5 fails a probe and then waits.
    std::fs::remove_file(&ready).unwrap();
    std::fs::remove_file(&go).unwrap();
    let holder = db.lock("shared").unwrap();
    assert!(holder.acquire(false).await.unwrap());
    let child = reference_background(&python, &path, "wait", &ready, &go);
    wait_for(&ready);
    assert_eq!(named_rows(&path, "shared"), 1);
    holder.release().await.unwrap();
    std::fs::write(&go, []).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "2.5 wait failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(named_rows(&path, "shared"), 0);

    // The expired 2.5 row is reaped by the first Rust acquire.
    let crashed = db
        .lock_with(
            "crashed",
            LockOptions {
                timeout: Some(Duration::from_secs(5)),
                ..LockOptions::default()
            },
        )
        .unwrap();
    assert!(crashed.acquire(true).await.unwrap());
    crashed.release().await.unwrap();

    // Rust "crashes" while holding: drop the handle without releasing. The
    // row stays until 2.5 waits out its lease.
    {
        let rust_crashed = db
            .lock_with(
                "rust-crashed",
                LockOptions {
                    lock_ttl: Duration::from_millis(300),
                    ..LockOptions::default()
                },
            )
            .unwrap();
        assert!(rust_crashed.acquire(false).await.unwrap());
    }
    drop(db);
    assert_eq!(lock_rows(&path), 1);
    reference(&python, &path, "verify");
    let after = unrelated(&path);
    for (table, rows) in &before {
        let found = after.iter().find(|(name, _)| name == table).unwrap();
        for row in rows {
            assert!(
                found.1.contains(row),
                "2.5 changed an unrelated {table} row: {row:?}"
            );
        }
    }
    assert_eq!(lock_rows(&path), 0);

    let db = open(&path).await;
    let verify = db.dict("verify");
    assert_eq!(
        verify.get("from").await.unwrap(),
        serde_json::json!({"who": "2.5"})
    );
    let leftover = db.lock("rust-crashed").unwrap();
    assert!(leftover.acquire(false).await.unwrap());
    leftover.release().await.unwrap();

    let connection = Connection::open(&path).unwrap();
    assert_eq!(
        connection
            .query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
}

#[tokio::test]
async fn a_cleared_lock_does_not_leave_a_waiter_behind() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("clear.db");
    let db = open(&path).await;
    let owner = db.lock("clear").unwrap();
    assert!(owner.acquire(false).await.unwrap());
    assert!(db.lock("clear").unwrap().clear().await.unwrap());
    assert_eq!(lock_rows(&path), 0);
    assert!(!db.lock("clear").unwrap().clear().await.unwrap());
    assert!(matches!(db.lock(""), Err(Error::Invalid(_))));
}
