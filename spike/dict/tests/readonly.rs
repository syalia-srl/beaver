//! The read-only open through the public Rust crate (issue #88).
//!
//! These tests are an external consumer: they link `beaver_dict` as a crate,
//! build a fixture through the public writers, then reopen it through
//! `Database::open_read_only`. The source file and every sidecar are hashed
//! before and after each open, so a passing test proves the open created no
//! table, no `-wal`, no `-shm` and no `-journal`.

use beaver_dict::{Database, Error, LogRange, SketchOptions};
use rusqlite::Connection;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            files.insert(
                entry.file_name().to_string_lossy().into_owned(),
                std::fs::read(entry.path()).unwrap(),
            );
        }
    }
    files
}

async fn seed(path: &str) {
    let db = Database::open(path.to_string()).await.unwrap();
    db.dict("sealed")
        .set("first", json!(1), None)
        .await
        .unwrap();
    db.list("letters").push(json!("a")).await.unwrap();
    db.queue("jobs")
        .unwrap()
        .put(json!({"n": 1}), 0.0)
        .await
        .unwrap();
    db.log("events")
        .unwrap()
        .append(json!({"n": 1}))
        .await
        .unwrap();
    db.blob("files")
        .unwrap()
        .put_raw("one".into(), vec![1, 2, 3], None)
        .await
        .unwrap();
    db.graph("g")
        .unwrap()
        .link("a".into(), "b".into(), "edge".into(), None)
        .await
        .unwrap();
    db.docs("d")
        .unwrap()
        .index_raw("doc".into(), r#"{"title":"hello"}"#.into(), true, true)
        .await
        .unwrap();
    db.vectors("v")
        .unwrap()
        .set("v1", vec![1.0, 2.0])
        .await
        .unwrap();
    db.sketch("s", SketchOptions::default())
        .unwrap()
        .add(b"member")
        .await
        .unwrap();
    db.flush_sketches().await.unwrap();
    db.channel("c")
        .unwrap()
        .publish(&json!("hello"))
        .await
        .unwrap();
}

async fn assert_reads(db: &Database) {
    assert_eq!(db.dict("sealed").get("first").await.unwrap(), json!(1));
    assert_eq!(db.list("letters").get(0).await.unwrap(), json!("a"));
    assert_eq!(db.list("letters").count().await.unwrap(), 1);
    let job = db.queue("jobs").unwrap().peek().await.unwrap().unwrap();
    assert_eq!(job.data, json!({"n": 1}));
    let events = db
        .log("events")
        .unwrap()
        .range(LogRange::default())
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data, json!({"n": 1}));
    assert_eq!(
        db.blob("files").unwrap().get("one").await.unwrap(),
        vec![1, 2, 3]
    );
    let edge = db.graph("g").unwrap().get("a", "b", "edge").await.unwrap();
    assert_eq!(edge.metadata, None);
    assert_eq!(
        db.docs("d").unwrap().get_raw("doc").await.unwrap().body,
        r#"{"title":"hello"}"#
    );
    assert_eq!(
        db.vectors("v").unwrap().get("v1").await.unwrap(),
        vec![1.0, 2.0]
    );
    assert!(
        db.sketch("s", SketchOptions::default())
            .unwrap()
            .contains(b"member", false)
            .await
            .unwrap()
    );
    assert_eq!(db.sketch_value("s").await.unwrap().is_some(), true);
    let history = db.channel("c").unwrap().history(10).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].payload, "\"hello\"");
}

#[tokio::test]
async fn a_sealed_file_reads_every_modality_and_refuses_every_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sealed.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;
    let before = snapshot(dir.path());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    }

    let db = Database::open_read_only(text.clone()).await.unwrap();
    assert!(db.read_only());
    assert_reads(&db).await;

    assert!(matches!(
        db.dict("sealed").set("x", json!(2), None).await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        db.list("letters").push(json!("b")).await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        db.queue("jobs").unwrap().put(json!(2), 0.0).await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        db.log("events").unwrap().append(json!(2)).await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        db.blob("files")
            .unwrap()
            .put_raw("two".into(), vec![4], None)
            .await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        db.graph("g")
            .unwrap()
            .link("b".into(), "c".into(), "edge".into(), None)
            .await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        db.docs("d")
            .unwrap()
            .index_raw("other".into(), "{}".into(), false, false)
            .await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        db.vectors("v").unwrap().set("v2", vec![3.0, 4.0]).await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        db.sketch("s", SketchOptions::default())
            .unwrap()
            .add(b"another")
            .await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        db.sketch("s", SketchOptions::default())
            .unwrap()
            .add_many(&[b"many".to_vec()])
            .await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        db.sketch("s", SketchOptions::default())
            .unwrap()
            .clear()
            .await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        db.sketch("s", SketchOptions::default())
            .unwrap()
            .merge(&db.sketch("other", SketchOptions::default()).unwrap())
            .await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        db.encrypted_dict("vault", "fixture".into()).await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        db.channel("c").unwrap().publish(&json!("no")).await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        db.lock("l").unwrap().acquire(false).await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(db.transaction().await, Err(Error::ReadOnly)));
    assert!(matches!(
        db.session(Some(true)).await,
        Err(Error::ReadOnly)
    ));
    assert!(db.session(Some(false)).await.is_ok());
    assert!(db.session(None).await.is_ok());

    // A loaded sketch flushes nothing, so its read still works.
    assert!(db
        .sketch("s", SketchOptions::default())
        .unwrap()
        .bytes()
        .await
        .is_ok());

    drop(db);

    // The timeout variant seals the same file and reads it the same way.
    let timed = Database::open_read_only_with_timeout(text.clone(), Duration::from_secs(1))
        .await
        .unwrap();
    assert!(timed.read_only());
    assert_eq!(timed.dict("sealed").get("first").await.unwrap(), json!(1));
    drop(timed);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    assert_eq!(snapshot(dir.path()), before);
}

#[tokio::test]
async fn a_missing_file_is_not_found_and_memory_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.db");
    let error = Database::open_read_only(missing.to_string_lossy().into_owned())
        .await
        .err().unwrap();
    assert!(matches!(error, Error::Io(ref io) if io.kind() == std::io::ErrorKind::NotFound));
    assert!(!missing.exists());

    let error = Database::open_read_only(":memory:".into()).await.err().unwrap();
    assert!(matches!(error, Error::Invalid(_)));

    // A `file:` URI and a directory both name something with no sealed file
    // behind it; the first is refused before SQLite, the second by SQLite.
    let error = Database::open_read_only("file:/tmp/sealed.db".into())
        .await
        .err()
        .unwrap();
    assert!(matches!(error, Error::Invalid(_)));

    let directory = tempfile::tempdir().unwrap();
    let error = Database::open_read_only(directory.path().to_string_lossy().into_owned())
        .await
        .err()
        .unwrap();
    assert!(matches!(error, Error::Sql(_)), "{error}");

    // A sidecar that exists but cannot be inspected is an error, not a file
    // with no sidecar.
    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("loop.db");
        std::fs::write(&path, b"not a database").unwrap();
        std::os::unix::fs::symlink("loop.db-wal", dir.path().join("loop.db-wal")).unwrap();
        let error = Database::open_read_only(path.to_string_lossy().into_owned())
            .await
            .err()
            .unwrap();
        assert!(matches!(error, Error::Io(_)), "{error}");
    }
}

#[tokio::test]
async fn a_partial_foreign_or_historical_schema_is_refused_without_a_write() {
    async fn refused(path: &Path, expect_legacy: bool) {
        let before = snapshot(path.parent().unwrap());
        let error = Database::open_read_only(path.to_string_lossy().into_owned())
            .await
            .err().unwrap();
        if expect_legacy {
            assert!(matches!(error, Error::LegacySchema(_)), "{error}");
        } else {
            assert!(matches!(error, Error::UnsupportedSchema(_)), "{error}");
        }
        assert_eq!(snapshot(path.parent().unwrap()), before);
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("partial.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch("DROP TABLE __beaver_edges__").unwrap();
    drop(raw);
    refused(&path, false).await;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("foreign.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;
    Connection::open(&path)
        .unwrap()
        .execute_batch("ALTER TABLE __beaver_dicts__ ADD COLUMN extra TEXT")
        .unwrap();
    refused(&path, false).await;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("version.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;
    Connection::open(&path)
        .unwrap()
        .pragma_update(None, "user_version", 2)
        .unwrap();
    refused(&path, false).await;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;
    Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE beaver_dicts (dict_name TEXT, key TEXT)")
        .unwrap();
    refused(&path, true).await;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sketch25.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;
    Connection::open(&path)
        .unwrap()
        .execute_batch("UPDATE __beaver_sketches__ SET data = x'00'")
        .unwrap();
    refused(&path, false).await;
    let aside: bool = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='__beaver_sketches_v2__')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!aside);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hot-journal.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;
    std::fs::write(format!("{}-journal", path.display()), b"hot").unwrap();
    let before = snapshot(dir.path());
    let error = Database::open_read_only(path.to_string_lossy().into_owned())
        .await
        .err().unwrap();
    assert!(matches!(error, Error::HotJournal(_)), "{error}");
    assert_eq!(snapshot(dir.path()), before);
}

#[tokio::test]
async fn a_hot_wal_from_a_live_writer_is_refused_and_a_checkpointed_one_reads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hot.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;

    let writer = Connection::open(&path).unwrap();
    writer
        .pragma_update(None, "wal_autocheckpoint", 0)
        .unwrap();
    writer
        .execute(
            "INSERT INTO __beaver_dicts__(dict_name, key, value, expires_at)
             VALUES ('sealed', 'second', '2', NULL)",
            [],
        )
        .unwrap();
    assert!(PathBuf::from(format!("{}-wal", path.display())).exists());

    let before = snapshot(dir.path());
    let error = Database::open_read_only(text.clone()).await.err().unwrap();
    assert!(matches!(error, Error::PendingWal(_)), "{error}");
    assert_eq!(snapshot(dir.path()), before);

    writer
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    drop(writer);

    let db = Database::open_read_only(text.clone()).await.unwrap();
    assert_eq!(db.dict("sealed").get("first").await.unwrap(), json!(1));
    assert_eq!(db.dict("sealed").get("second").await.unwrap(), json!(2));
    drop(db);

    // A WAL that holds only its header has no frame to lose, and an empty
    // rollback journal has no transaction to recover.
    std::fs::write(format!("{}-wal", path.display()), [0u8; 32]).unwrap();
    let db = Database::open_read_only(text.clone()).await.unwrap();
    assert_eq!(db.dict("sealed").get("first").await.unwrap(), json!(1));
    drop(db);
    std::fs::remove_file(format!("{}-wal", path.display())).unwrap();

    std::fs::write(format!("{}-journal", path.display()), b"").unwrap();
    let db = Database::open_read_only(text).await.unwrap();
    assert_eq!(db.dict("sealed").get("second").await.unwrap(), json!(2));
}
