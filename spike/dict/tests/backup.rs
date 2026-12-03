use beaver_dict::{
    CheckpointMode, Database, Error, MigrateCancellation, restore_database, restore_database_with,
};
use rusqlite::Connection;
use serde_json::json;
use std::path::Path;
use std::time::Duration;

fn integrity(path: &Path) {
    let sqlite = Connection::open(path).unwrap();
    let result: String = sqlite
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(result, "ok");
}

#[tokio::test]
async fn backup_and_restore_read_committed_wal_and_preserve_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.db");
    let backup = dir.path().join("backup.db");
    let restored = dir.path().join("restored.db");
    let db = Database::open(source.display().to_string()).await.unwrap();
    db.encrypted_dict("security", "test passphrase".into())
        .await
        .unwrap()
        .set("key", json!({"value": 7}), None)
        .await
        .unwrap();
    let writer = Connection::open(&source).unwrap();
    writer
        .execute_batch(
            "PRAGMA wal_autocheckpoint=0;
         CREATE TABLE app(value INTEGER);
         INSERT INTO app VALUES (1);
         BEGIN IMMEDIATE;
         INSERT INTO app VALUES (2);",
        )
        .unwrap();

    let read = Database::open_read_only(source.display().to_string())
        .await
        .unwrap();
    read.backup(backup.clone()).await.unwrap();
    assert!(matches!(
        read.checkpoint(CheckpointMode::Passive).await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        restore_database_with(&source, &restored, true, &MigrateCancellation::new()),
        Err(Error::ReadOnlyUnavailable(_))
    ));
    restore_database(&source, &restored).unwrap();
    writer.execute_batch("COMMIT").unwrap();
    for path in [&backup, &restored] {
        assert_eq!(
            Connection::open(path)
                .unwrap()
                .query_row("SELECT sum(value) FROM app", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        integrity(path);
        let copied = Database::open_read_only(path.display().to_string())
            .await
            .unwrap();
        assert!(matches!(
            copied.dict("security").get("key").await,
            Err(Error::CredentialsRequired)
        ));
        assert_eq!(
            copied
                .encrypted_dict("security", "test passphrase".into())
                .await
                .unwrap()
                .get("key")
                .await
                .unwrap(),
            json!({"value": 7})
        );
    }
    integrity(&source);
}

#[tokio::test]
async fn checkpoint_reports_busy_and_truncates_after_reader_releases() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.db");
    let db = Database::open_with_timeout(source.display().to_string(), Duration::ZERO)
        .await
        .unwrap();
    db.dict("data").set("k", json!(1), None).await.unwrap();
    let reader = Connection::open(&source).unwrap();
    reader
        .execute_batch("BEGIN; SELECT * FROM __beaver_dicts__")
        .unwrap();
    db.dict("data").set("k", json!(2), None).await.unwrap();
    let passive = db.checkpoint(CheckpointMode::Passive).await.unwrap();
    assert!(!passive.busy);
    assert!(passive.log_frames > passive.checkpointed_frames);
    for mode in [
        CheckpointMode::Full,
        CheckpointMode::Restart,
        CheckpointMode::Truncate,
    ] {
        assert!(db.checkpoint(mode).await.unwrap().busy);
    }
    reader.execute_batch("ROLLBACK").unwrap();
    let done = db.checkpoint(CheckpointMode::Truncate).await.unwrap();
    assert_eq!(
        (done.busy, done.log_frames, done.checkpointed_frames),
        (false, 0, 0)
    );
}

#[test]
fn restore_refuses_aliases_or_existing_sidecars_and_cleans_failed_copy() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.db");
    let target = dir.path().join("target.db");
    Connection::open(&source)
        .unwrap()
        .execute_batch("CREATE TABLE app(id)")
        .unwrap();
    let original = std::fs::read(&source).unwrap();
    assert!(matches!(
        restore_database(&source, &source),
        Err(Error::DestinationExists(_))
    ));
    assert!(matches!(
        restore_database(&source, source.with_file_name("source.db-wal")),
        Err(Error::Invalid(_))
    ));
    std::fs::hard_link(&source, &target).unwrap();
    assert!(matches!(
        restore_database(&source, &target),
        Err(Error::AmbiguousSource(_))
    ));
    #[cfg(unix)]
    {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert!(matches!(
            runtime.block_on(Database::open(format!("file:{}", target.display()))),
            Err(Error::AmbiguousSource(_))
        ));
    }
    std::fs::remove_file(&target).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir.path().join("missing"), &target).unwrap();
        assert!(matches!(
            restore_database(&source, &target),
            Err(Error::DestinationExists(_))
        ));
        std::fs::remove_file(&target).unwrap();
    }
    let wal = dir.path().join("target.db-wal");
    std::fs::write(&wal, b"sentinel").unwrap();
    assert!(matches!(
        restore_database(&source, &target),
        Err(Error::DestinationExists(_))
    ));
    assert_eq!(std::fs::read(&wal).unwrap(), b"sentinel");
    let broken = dir.path().join("broken.db");
    std::fs::write(&broken, b"invalid SQLite").unwrap();
    assert!(restore_database(broken, &target).is_err());
    let cancel = MigrateCancellation::new();
    cancel.cancel();
    assert!(matches!(
        restore_database_with(&source, &target, false, &cancel),
        Err(Error::Cancelled)
    ));
    assert!(!target.exists());
    assert_eq!(std::fs::read(&source).unwrap(), original);
    assert_eq!(dir.path().read_dir().unwrap().count(), 3);
}

#[tokio::test]
async fn native_open_rejects_sqlite_uris_with_ambiguous_pathnames() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    for uri in [
        format!("file:{}%20", path.display()),
        format!("file://localhost{}", path.display()),
        format!("file:{}?mode=rwc&vfs=unix", path.display()),
    ] {
        assert!(matches!(
            Database::open(uri).await,
            Err(Error::AmbiguousSource(_))
        ));
    }
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

#[test]
fn cancellation_while_native_blocking_pool_is_saturated() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(":memory:".into()).await.unwrap();
        let (started, running) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            let _ = blocked.recv();
        });
        running.await.unwrap();

        let target = dir.path().join("cancelled.db");
        let cancel = MigrateCancellation::new();
        let mut copy = std::pin::pin!(db.backup_with(&target, &cancel));
        // Poll once while the only blocking thread is occupied. This takes
        // the connection lease and dispatches native work to the queue.
        assert!(futures_lite::future::poll_once(&mut copy).await.is_none());
        cancel.cancel();
        cancel.cancel();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), &mut copy).await,
            Ok(Err(Error::Cancelled))
        ));
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
        release.send(()).unwrap();
        blocker.await.unwrap();
        let next = dir.path().join("next.db");
        db.backup(next.clone()).await.unwrap();
        integrity(&next);
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    });
}

#[cfg(windows)]
#[tokio::test]
async fn windows_refuses_a_multiply_linked_source_before_sqlite_opens_it() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.db");
    let alias = dir.path().join("alias.db");
    let target = dir.path().join("copy.db");
    // Invalid bytes establish that the refusal precedes SQLite parsing.
    std::fs::write(&source, b"not SQLite").unwrap();
    std::fs::hard_link(&source, &alias).unwrap();
    for sealed in [false, true] {
        assert!(matches!(
            restore_database_with(&alias, &target, sealed, &MigrateCancellation::new()),
            Err(Error::AmbiguousSource(_))
        ));
    }
    assert!(matches!(
        Database::open(alias.display().to_string()).await,
        Err(Error::AmbiguousSource(_))
    ));
    assert!(!target.exists());
    assert_eq!(dir.path().read_dir().unwrap().count(), 2);
}

#[cfg(windows)]
#[test]
fn windows_reserves_absent_sidecars_under_case_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.db");
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch("CREATE TABLE app AS SELECT 42 AS value")
        .unwrap();
    let before = std::fs::read(&source).unwrap();
    let child = dir.path().join("child");
    std::fs::create_dir(&child).unwrap();
    let target = child.join("..").join("LIVE.DB-JOURNAL");
    let lower = dir.path().join("live.db-journal");
    assert!(!lower.exists());
    let result = restore_database(&source, &target);
    eprintln!(
        "case-variant restore: {result:?}; target exists: {}; SQLite spelling exists: {}",
        target.exists(),
        lower.exists()
    );
    assert_eq!(std::fs::read(&source).unwrap(), before);
    integrity(&source);
    assert!(matches!(result, Err(Error::Invalid(_))));
    assert!(!lower.exists());
    for name in ["LIVE.DB-WAL", "LIVE.DB-SHM", "LIVE.DB-MJ000000900"] {
        let target = child.join("..").join(name);
        assert!(matches!(
            restore_database(&source, &target),
            Err(Error::Invalid(_))
        ));
        assert!(!target.exists());
    }
}

#[cfg(windows)]
#[test]
fn windows_wal_writer_process() {
    use std::io::{BufRead, Write};

    let Some(source) = std::env::var_os("BEAVER_TEST_WINDOWS_WAL_SOURCE") else {
        return;
    };
    let writer = Connection::open(source).unwrap();
    writer
        .execute_batch(
            "PRAGMA wal_autocheckpoint=0;
             BEGIN IMMEDIATE; INSERT INTO app VALUES (42); COMMIT;",
        )
        .unwrap();
    println!("BEAVER-WAL-COMMITTED");
    std::io::stdout().flush().unwrap();
    // Keep the committed frames in the WAL until the parent is done.
    let mut stop = String::new();
    std::io::stdin().lock().read_line(&mut stop).unwrap();
}

#[cfg(windows)]
#[tokio::test]
async fn windows_copies_cross_process_wal_and_rejects_post_open_hard_link() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.db");
    let backup = dir.path().join("backup.db");
    let restored = dir.path().join("restored.db");
    let alias = dir.path().join("alias.db");
    let db = Database::open(source.display().to_string()).await.unwrap();
    let setup = Connection::open(&source).unwrap();
    setup
        .execute_batch("CREATE TABLE app(value INTEGER)")
        .unwrap();
    assert_eq!(
        setup
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    let main = std::fs::read(&source).unwrap();
    let mut writer = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "windows_wal_writer_process", "--nocapture"])
        .env("BEAVER_TEST_WINDOWS_WAL_SOURCE", &source)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = writer.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    assert!(
        lines
            .by_ref()
            .any(|line| line.unwrap() == "BEAVER-WAL-COMMITTED")
    );
    let wal = dir.path().join("live.db-wal");
    let frames = std::fs::read(&wal).unwrap();
    assert!(frames.len() > 32);
    assert_eq!(std::fs::read(&source).unwrap(), main);

    // Check the absent rollback journal while the live WAL and SHM exist.
    let reserved = dir.path().join("LIVE.DB-JOURNAL");
    assert!(matches!(db.backup(&reserved).await, Err(Error::Invalid(_))));
    assert!(!reserved.exists());
    db.backup(&backup).await.unwrap();
    restore_database(&source, &restored).unwrap();
    for path in [&backup, &restored] {
        assert_app_value(path);
    }

    std::fs::hard_link(&source, &alias).unwrap();
    let before = std::fs::read(&backup).unwrap();
    assert!(matches!(
        db.backup(&backup).await,
        Err(Error::AmbiguousSource(_))
    ));
    assert!(matches!(
        restore_database(&alias, &restored),
        Err(Error::AmbiguousSource(_))
    ));
    assert_eq!(std::fs::read(&source).unwrap(), main);
    assert_eq!(std::fs::read(&alias).unwrap(), main);
    assert_eq!(std::fs::read(&wal).unwrap(), frames);
    assert_eq!(std::fs::read(&backup).unwrap(), before);
    assert_app_value(&source);
    assert_app_value(&backup);
    assert_app_value(&restored);
    drop(writer.stdin.take());
    assert!(writer.wait().unwrap().success());
}

#[cfg(windows)]
fn assert_app_value(path: &Path) {
    integrity(path);
    assert_eq!(
        Connection::open(path)
            .unwrap()
            .query_row("SELECT value FROM app", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        42
    );
}
