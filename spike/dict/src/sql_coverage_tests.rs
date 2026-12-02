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
    tx.sql_execute("INSERT INTO app(value) VALUES (?1)", one("kept"))
        .await
        .unwrap();
    tx.dict("managed")
        .set("key", json!({"value": 2}), None)
        .await
        .unwrap();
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
    assert!(!task.is_finished(), "raw SQL must wait for the open transaction");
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
    db.dict("managed")
        .set("key", json!(1), None)
        .await
        .unwrap();
    let error = db
        .sql_execute("DELETE FROM __beaver_dicts__", SqlArguments::default())
        .await
        .unwrap_err();
    assert!(matches!(error, Error::SqlDenied(_)), "{error}");
    assert_eq!(db.dict("managed").get("key").await.unwrap(), json!(1));
}
