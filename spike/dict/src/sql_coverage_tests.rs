use super::{Database, Error, SqlArguments, SqlParam};
use rusqlite::Connection;
use serde_json::json;
use std::time::Duration;

fn path(file: &tempfile::NamedTempFile) -> String {
    file.path().display().to_string()
}

fn args(values: impl IntoIterator<Item = SqlParam>) -> SqlArguments {
    SqlArguments::positional(values)
}

fn one(value: &str) -> SqlArguments {
    args([SqlParam::Text(value.into())])
}

#[tokio::test]
async fn raw_sql_round_trips_values_and_is_visible_to_another_reader() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let db = Database::open(path(&file)).await.unwrap();
    db.sql_execute(
        "CREATE TABLE app(id INTEGER PRIMARY KEY, label TEXT, amount REAL, data BLOB)",
        SqlArguments::default(),
    )
    .await
    .unwrap();
    let insert = db
        .sql_execute(
            "INSERT INTO app(label, amount, data) VALUES (?1, ?2, ?3)",
            args([
                SqlParam::Text("one".into()),
                SqlParam::Real(1.5),
                SqlParam::Blob(vec![0, 1, 2, 255]),
            ]),
        )
        .await
        .unwrap();
    assert_eq!(insert.changes, 1);
    assert!(insert.last_insert_rowid > 0);
    db.sql_execute(
        "INSERT INTO app(label, amount, data) VALUES (?1, ?2, ?3)",
        args([SqlParam::Text("two".into()), SqlParam::Null, SqlParam::Null]),
    )
    .await
    .unwrap();
    db.sql_executemany(
        "INSERT INTO app(label, amount, data) VALUES (?1, ?2, ?3)",
        vec![
            args([
                SqlParam::Text("three".into()),
                SqlParam::Integer(3),
                SqlParam::Null,
            ]),
            args([
                SqlParam::Text("four".into()),
                SqlParam::Integer(4),
                SqlParam::Blob(vec![9]),
            ]),
        ],
    )
    .await
    .unwrap();

    let rows = db
        .sql_execute(
            "SELECT label, amount, data FROM app ORDER BY id",
            SqlArguments::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        rows.columns,
        vec!["label".to_owned(), "amount".to_owned(), "data".to_owned()]
    );
    assert_eq!(rows.rows[0][0], SqlParam::Text("one".into()));
    assert_eq!(rows.rows[0][1], SqlParam::Real(1.5));
    assert_eq!(rows.rows[0][2], SqlParam::Blob(vec![0, 1, 2, 255]));
    assert_eq!(rows.rows[1][1], SqlParam::Null);
    assert_eq!(rows.rows[1][2], SqlParam::Null);

    // A separate SQLite reader sees committed autocommit writes.
    let reader = Connection::open(file.path()).unwrap();
    let count: i64 = reader
        .query_row("SELECT count(*) FROM app", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 4);
    let blob: Vec<u8> = reader
        .query_row("SELECT data FROM app WHERE label='one'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(blob, vec![0, 1, 2, 255]);
}

#[tokio::test]
async fn a_script_does_not_commit_a_managed_transaction() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let db = Database::open(path(&file)).await.unwrap();
    db.sql_execute("CREATE TABLE app(value INTEGER)", SqlArguments::default())
        .await
        .unwrap();
    let tx = db.transaction().await.unwrap();
    tx.sql_executescript(
        "INSERT INTO app(value) VALUES (1);
         INSERT INTO app(value) VALUES (2);
         INSERT INTO app(value) VALUES (3);",
    )
    .await
    .unwrap();
    assert_eq!(
        tx.sql_execute("SELECT count(*) FROM app", SqlArguments::default())
            .await
            .unwrap()
            .rows[0][0],
        SqlParam::Integer(3)
    );
    tx.finish(false).await.unwrap();
    let count = db
        .sql_execute("SELECT count(*) FROM app", SqlArguments::default())
        .await
        .unwrap();
    assert_eq!(count.rows[0][0], SqlParam::Integer(0));

    let tx = db.transaction().await.unwrap();
    tx.sql_executescript("INSERT INTO app(value) VALUES (4); INSERT INTO app(value) VALUES (5);")
        .await
        .unwrap();
    tx.finish(true).await.unwrap();
    let count = db
        .sql_execute("SELECT count(*) FROM app", SqlArguments::default())
        .await
        .unwrap();
    assert_eq!(count.rows[0][0], SqlParam::Integer(2));
}

#[tokio::test]
async fn raw_and_manager_writes_share_one_transaction_and_one_rollback() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let db = Database::open(path(&file)).await.unwrap();
    db.sql_execute("CREATE TABLE app(value TEXT)", SqlArguments::default())
        .await
        .unwrap();
    let tx = db.transaction().await.unwrap();
    tx.sql_execute("INSERT INTO app(value) VALUES (?1)", one("app"))
        .await
        .unwrap();
    tx.dict("managed")
        .set("key", json!({"value": 1}), None)
        .await
        .unwrap();
    assert_eq!(
        tx.sql_execute("SELECT count(*) FROM app", SqlArguments::default())
            .await
            .unwrap()
            .rows[0][0],
        SqlParam::Integer(1)
    );
    tx.finish(false).await.unwrap();

    assert_eq!(
        db.sql_execute("SELECT count(*) FROM app", SqlArguments::default())
            .await
            .unwrap()
            .rows[0][0],
        SqlParam::Integer(0)
    );
    let error = db.dict("managed").get("key").await.unwrap_err();
    assert!(matches!(error, Error::Missing(_)), "{error}");

    let tx = db.transaction().await.unwrap();
    let (cursor, metadata) = tx
        .sql_cursor(
            "INSERT INTO app(value) VALUES (?1) RETURNING value",
            one("kept"),
        )
        .await
        .unwrap();
    assert_eq!(metadata.rowcount, None);
    let nested = tx.nested().await.unwrap();
    nested
        .dict("managed")
        .set("key", json!({"value": 2}), None)
        .await
        .unwrap();
    nested.finish(true).await.unwrap();
    let returned = cursor.fetch(1).await.unwrap();
    assert_eq!(returned.rows, [[SqlParam::Text("kept".into())]]);
    assert_eq!(returned.rowcount, Some(1));
    cursor.close().await.unwrap();
    tx.finish(true).await.unwrap();
    assert_eq!(
        db.sql_execute("SELECT count(*) FROM app", SqlArguments::default())
            .await
            .unwrap()
            .rows[0][0],
        SqlParam::Integer(1)
    );
    assert_eq!(
        db.dict("managed").get("key").await.unwrap(),
        json!({"value": 2})
    );
}

#[tokio::test]
async fn a_nested_scope_uses_the_root_and_only_the_root_finishes() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let db = Database::open(path(&file)).await.unwrap();
    db.sql_execute("CREATE TABLE app(value INTEGER)", SqlArguments::default())
        .await
        .unwrap();
    let root = db.transaction().await.unwrap();
    root.sql_execute("INSERT INTO app(value) VALUES (1)", SqlArguments::default())
        .await
        .unwrap();
    let nested = root.nested().await.unwrap();
    nested
        .sql_execute("INSERT INTO app(value) VALUES (2)", SqlArguments::default())
        .await
        .unwrap();
    nested.finish(true).await.unwrap();
    assert_eq!(
        root.sql_execute("SELECT count(*) FROM app", SqlArguments::default())
            .await
            .unwrap()
            .rows[0][0],
        SqlParam::Integer(2)
    );
    root.finish(false).await.unwrap();
    assert_eq!(
        db.sql_execute("SELECT count(*) FROM app", SqlArguments::default())
            .await
            .unwrap()
            .rows[0][0],
        SqlParam::Integer(0)
    );
}

#[tokio::test]
async fn another_task_waits_for_the_transaction_then_reads_its_commit() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let db = Database::open(path(&file)).await.unwrap();
    db.sql_execute("CREATE TABLE app(value TEXT)", SqlArguments::default())
        .await
        .unwrap();
    let tx = db.transaction().await.unwrap();
    tx.sql_execute("INSERT INTO app(value) VALUES (?1)", one("inside"))
        .await
        .unwrap();
    let writer = db.clone();
    let task = tokio::spawn(async move {
        writer
            .sql_execute("INSERT INTO app(value) VALUES (?1)", one("after"))
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !task.is_finished(),
        "raw SQL must wait for the open transaction"
    );
    tx.finish(true).await.unwrap();
    task.await.unwrap().unwrap();
    assert_eq!(
        db.sql_execute("SELECT count(*) FROM app", SqlArguments::default())
            .await
            .unwrap()
            .rows[0][0],
        SqlParam::Integer(2)
    );
}

#[tokio::test]
async fn read_only_and_sealed_opens_refuse_raw_writes_without_touching_the_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("app.db");
    let text = path.display().to_string();
    {
        let db = Database::open(text.clone()).await.unwrap();
        db.sql_execute(
            "CREATE TABLE app(id INTEGER PRIMARY KEY, value BLOB, note TEXT)",
            SqlArguments::default(),
        )
        .await
        .unwrap();
        db.sql_execute(
            "INSERT INTO app(value, note) VALUES (?1, ?2)",
            args([SqlParam::Blob(vec![1, 2, 3]), SqlParam::Null]),
        )
        .await
        .unwrap();
    }
    let before = std::fs::read(&path).unwrap();

    for db in [
        Database::open_read_only(text.clone()).await.unwrap(),
        Database::open_sealed_read_only(text.clone()).await.unwrap(),
    ] {
        let rows = db
            .sql_execute("SELECT value, note FROM app", SqlArguments::default())
            .await
            .unwrap();
        assert_eq!(rows.rows[0][0], SqlParam::Blob(vec![1, 2, 3]));
        assert_eq!(rows.rows[0][1], SqlParam::Null);
        assert_eq!(
            db.sql_execute("PRAGMA table_info(app)", SqlArguments::default())
                .await
                .unwrap()
                .rows
                .len(),
            3
        );
        let write = db
            .sql_execute(
                "INSERT INTO app(value, note) VALUES (?1, ?2)",
                args([SqlParam::Null, SqlParam::Text("no".into())]),
            )
            .await
            .unwrap_err();
        assert!(matches!(write, Error::ReadOnly), "{write}");
        let script = db
            .sql_executescript("INSERT INTO app(value, note) VALUES (NULL, 'no');")
            .await
            .unwrap_err();
        assert!(matches!(script, Error::ReadOnly), "{script}");
    }
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[tokio::test]
async fn raw_sql_denies_control_attach_and_beaver_tables_on_a_live_database() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let db = Database::open(path(&file)).await.unwrap();
    for sql in [
        "BEGIN",
        "COMMIT",
        "SAVEPOINT before",
        "ATTACH ':memory:' AS other",
    ] {
        let error = db
            .sql_execute(sql, SqlArguments::default())
            .await
            .unwrap_err();
        assert!(matches!(error, Error::SqlDenied(_)), "{sql}: {error}");
    }
    db.dict("managed").set("key", json!(1), None).await.unwrap();
    let error = db
        .sql_execute("DELETE FROM __beaver_dicts__", SqlArguments::default())
        .await
        .unwrap_err();
    assert!(matches!(error, Error::SqlDenied(_)), "{error}");
    assert_eq!(db.dict("managed").get("key").await.unwrap(), json!(1));
}

#[tokio::test]
async fn cursor_batches_are_bounded_and_release_the_engine_lease() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let (cursor, metadata) = db
        .sql_cursor(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n
             WHERE i < 1000000000) SELECT i FROM n; -- one statement",
            ().into(),
        )
        .await
        .unwrap();
    assert_eq!(metadata.columns, ["i"]);
    assert_eq!(
        cursor.fetch(1).await.unwrap().rows,
        [[SqlParam::Integer(1)]]
    );
    assert_eq!(cursor.fetch(usize::MAX).await.unwrap().rows.len(), 64);
    assert_eq!(
        db.sql_execute("SELECT 1", ().into())
            .await
            .unwrap()
            .rows
            .len(),
        1
    );
    cursor.close().await.unwrap();
    assert!(matches!(cursor.fetch(1).await, Err(Error::Cancelled)));
}

#[tokio::test]
async fn cursor_metadata_and_authorizer_cover_direct_and_indirect_writes() {
    let db = Database::open(":memory:".into()).await.unwrap();
    db.sql_executescript(
        "CREATE TABLE app(value);         CREATE TABLE __beaver_probe__(value);         CREATE TEMP TABLE shadow(value);",
    )
    .await
    .unwrap_err();
    db.sql_executescript("CREATE TEMP TABLE shadow(value)")
        .await
        .unwrap();
    for sql in [
        "PRAGMA wal_checkpoint",
        "PRAGMA optimize",
        "SELECT load_extension('plugin')",
        "ALTER TABLE temp.shadow RENAME TO __beaver_probe__",
        "CREATE TEMP VIEW __BEAVER_PROBE__ AS SELECT 1",
        "REINDEX",
        "ANALYZE",
    ] {
        assert!(
            matches!(
                db.sql_cursor(sql, ().into()).await,
                Err(Error::SqlDenied(_))
            ),
            "{sql}"
        );
    }
    assert!(matches!(
        db.sql_cursor("SELECT 1; SELECT 2", ().into()).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        db.sql_cursor("SELECT '\0'", ().into()).await,
        Err(Error::Invalid(_))
    ));
    let (cursor, metadata) = db
        .sql_cursor(
            "INSERT INTO app VALUES (?), (?) RETURNING value",
            args([SqlParam::Integer(1), SqlParam::Integer(2)]),
        )
        .await
        .unwrap();
    assert_eq!(metadata.rowcount, None);
    assert_eq!(cursor.fetch(2).await.unwrap().rowcount, Some(2));
    cursor.close().await.unwrap();

    let tx = db.transaction().await.unwrap();
    let (cursor, _) = tx
        .sql_cursor("SELECT value FROM app", ().into())
        .await
        .unwrap();
    assert_eq!(cursor.fetch(1).await.unwrap().rows.len(), 1);
    cursor.close().await.unwrap();
    tx.finish(false).await.unwrap();
}

#[tokio::test]
async fn dropping_a_long_sql_future_releases_the_engine_lease() {
    let db = Database::open(":memory:".into()).await.unwrap();
    db.sql_executescript("CREATE TABLE app(id INTEGER PRIMARY KEY); INSERT INTO app VALUES (1)")
        .await
        .unwrap();
    for commit in [false, true] {
        let session = db.transaction().await.unwrap();
        session
            .sql_execute("INSERT INTO app VALUES (2)", ().into())
            .await
            .unwrap();
        let error = session
            .sql_execute("INSERT OR ROLLBACK INTO app VALUES (1)", ().into())
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Sql(_)));
        assert!(matches!(
            session.in_transaction().await,
            Err(Error::SessionClosed)
        ));
        let finished = session.finish(commit).await;
        if commit {
            assert!(matches!(finished, Err(Error::SessionClosed)));
        } else {
            finished.unwrap();
        }
        assert_eq!(
            db.sql_execute("SELECT id FROM app", ().into())
                .await
                .unwrap()
                .rows,
            [[SqlParam::Integer(1)]]
        );
    }
    let slow = db.sql_cursor(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n
         WHERE i < 1000000000) SELECT sum(i) FROM n",
        ().into(),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), slow)
            .await
            .is_err()
    );
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        db.sql_execute("SELECT 1", ().into()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.rows, [[SqlParam::Integer(1)]]);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn disk_full_keeps_the_cursor_error_and_committed_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spill.db").to_string_lossy().into_owned();
    let db = Database::open(path.clone()).await.unwrap();
    db.sql_executescript("CREATE TABLE app(id INTEGER PRIMARY KEY)")
        .await
        .unwrap();

    let (cursor, _) = db
        .sql_cursor(
            "INSERT INTO app VALUES (1), (2) RETURNING id, zeroblob(16384)",
            ().into(),
        )
        .await
        .unwrap();
    db.write_cursors
        .disk_full
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let managed = db.dict("managed");
    let error = managed.set("failed", json!(1), None).await.unwrap_err();
    let Error::SqlDrainFailed(cause) = error else {
        panic!("{error}");
    };
    assert!(matches!(cause.as_ref(), Error::Io(error) if error.raw_os_error() == Some(28)));
    for error in [
        cursor.fetch(1).await.unwrap_err(),
        cursor.close().await.unwrap_err(),
        cursor.fetch(1).await.unwrap_err(),
    ] {
        assert!(
            matches!(error, Error::SqlCursorFailed(ref saved) if std::sync::Arc::ptr_eq(saved, &cause))
        );
    }
    assert!(!cursor.needs_cleanup());
    assert!(!std::fs::read_dir("/proc/self/fd").unwrap().any(|entry| {
        entry
            .ok()
            .and_then(|fd| std::fs::read_link(fd.path()).ok())
            .is_some_and(|target| target == std::path::Path::new("/dev/full"))
    }));
    {
        let connection = db.connection.lock_arc().await;
        unsafe {
            use rusqlite::ffi;
            let handle = connection.handle();
            let mut statement = ffi::sqlite3_next_stmt(handle, std::ptr::null_mut());
            while !statement.is_null() {
                let sql = std::ffi::CStr::from_ptr(ffi::sqlite3_sql(statement));
                assert!(!sql.to_bytes().ends_with(b"zeroblob(16384)"));
                statement = ffi::sqlite3_next_stmt(handle, statement);
            }
        }
    }
    let other = Database::open(path).await.unwrap();
    assert_eq!(
        other
            .sql_execute("SELECT count(*) FROM app", ().into())
            .await
            .unwrap()
            .rows,
        [[SqlParam::Integer(2)]]
    );
    assert!(matches!(
        managed.get("failed").await,
        Err(Error::Missing(_))
    ));
    let (next, _) = db
        .sql_cursor("INSERT INTO app VALUES (3) RETURNING id", ().into())
        .await
        .unwrap();
    managed.set("next", json!(1), None).await.unwrap();
    assert_eq!(next.fetch(1).await.unwrap().rows, [[SqlParam::Integer(3)]]);

    let tx = db.transaction().await.unwrap();
    let (bad, _) = tx
        .sql_cursor(
            "INSERT INTO app VALUES (4), (5)
         RETURNING CASE id WHEN 4 THEN 'ok' ELSE CAST(X'FF' AS TEXT) END",
            ().into(),
        )
        .await
        .unwrap();
    let error = tx
        .dict("managed")
        .set("rollback", json!(1), None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::SqlDrainFailed(cause) if matches!(cause.as_ref(), Error::Invalid(_)))
    );
    assert!(tx.in_transaction().await.unwrap());
    assert!(bad.close().await.is_err());
    tx.finish(false).await.unwrap();
    assert_eq!(
        other
            .sql_execute("SELECT count(*) FROM app", ().into())
            .await
            .unwrap()
            .rows,
        [[SqlParam::Integer(3)]]
    );
}

#[tokio::test]
async fn dropping_fetch_while_waiting_for_lease_retires_retained_spool() {
    let db = Database::open(":memory:".into()).await.unwrap();
    db.sql_executescript("CREATE TABLE app(id)").await.unwrap();
    let (cursor, _) = db
        .sql_cursor("INSERT INTO app VALUES (1), (2) RETURNING id", ().into())
        .await
        .unwrap();
    let tx = db.transaction().await.unwrap();
    assert!(cursor.needs_cleanup());
    assert!(
        tokio::time::timeout(Duration::from_millis(30), cursor.fetch(1))
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while cursor.needs_cleanup() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), cursor.close())
        .await
        .unwrap()
        .unwrap();
    tx.finish(false).await.unwrap();
    assert!(matches!(cursor.fetch(1).await, Err(Error::Cancelled)));
}
