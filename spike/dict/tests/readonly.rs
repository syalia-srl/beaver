//! Read-only opens through the public Rust crate (issue #88, review #89).
//!
//! These tests are an external consumer: they link `beaver_dict` as a crate,
//! build a fixture through the public writers, then reopen it. The default
//! mode must use SQLite's own read-only connection, so a writer that is
//! already open, one that starts after the open, a hot WAL and a checkpointed
//! WAL all read the committed state. The explicit sealed mode is the only one
//! that promises `immutable=1`.
//!
//! Cross-process cases re-exec this test binary as a writer. The source and
//! every sidecar that carries user data are hashed before and after a read.

use beaver_dict::{
    CancelToken, Database, Error, Filter, Format, LogRange, Operator, SketchOptions,
};
use rusqlite::Connection;
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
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

fn data_snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    // SQLite may map or create its shared-memory coordination file on an
    // ordinary read. That is not a user-data write; the database and -wal are.
    snapshot(dir)
        .into_iter()
        .filter(|(name, data)| {
            !name.ends_with("-shm")
                && (!(name.ends_with("-wal") || name.ends_with("-journal")) || !data.is_empty())
        })
        .collect()
}

fn digest(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

async fn seed(path: &str) {
    let db = Database::open(path.to_string()).await.unwrap();
    db.dict("sealed")
        .set("first", json!(1), None)
        .await
        .unwrap();
    db.encrypted_dict("locked", "correct horse battery staple".into())
        .await
        .unwrap()
        .set("credential", json!({"role": "admin"}), None)
        .await
        .unwrap();
    db.list("letters").push(json!("a")).await.unwrap();
    db.queue("jobs")
        .unwrap()
        .put(json!({"n": 1}), 0.0)
        .await
        .unwrap();
    db.indexed_log("events", vec!["n".into()])
        .unwrap()
        .append(json!({"n": 1}))
        .await
        .unwrap();
    db.indexed_log("events", vec!["n".into()])
        .unwrap()
        .reindex(None)
        .await
        .unwrap();
    db.log("plain")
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

async fn assert_modalities(db: &Database) {
    assert_eq!(db.dict("sealed").get("first").await.unwrap(), json!(1));
    assert_eq!(db.list("letters").get(0).await.unwrap(), json!("a"));
    assert_eq!(db.list("letters").count().await.unwrap(), 1);
    let job = db.queue("jobs").unwrap().peek().await.unwrap().unwrap();
    assert_eq!(job.data, json!({"n": 1}));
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
    assert!(db.sketch_value("s").await.unwrap().is_some());
    let history = db.channel("c").unwrap().history(10).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].payload, "\"hello\"");
}

async fn assert_encrypted_reads(db: &Database) {
    let secret = "correct horse battery staple".to_string();
    let locked = db.encrypted_dict("locked", secret).await.unwrap();
    assert_eq!(
        locked.get("credential").await.unwrap(),
        json!({"role": "admin"})
    );
    assert!(matches!(
        db.encrypted_dict("locked", "wrong secret".into()).await,
        Err(Error::IncorrectCredentials)
    ));
    assert!(matches!(
        db.encrypted_dict("locked", String::new()).await,
        Err(Error::CredentialsRequired)
    ));
    // A plaintext dictionary has no metadata to authenticate: initializing it
    // would be a write.
    assert!(matches!(
        db.encrypted_dict("sealed", "secret".into()).await,
        Err(Error::ReadOnly)
    ));
}

async fn assert_indexed_log_reads(db: &Database) {
    let filter = Filter {
        path: "n".into(),
        operator: Operator::Eq,
        value: json!(1),
    };
    let rows = db
        .indexed_log("events", vec!["n".into()])
        .unwrap()
        .range(LogRange {
            filters: vec![filter.clone()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);

    let indexes = db
        .indexed_log("events", vec!["n".into()])
        .unwrap()
        .indexes()
        .await
        .unwrap();
    assert!(indexes.iter().any(|index| index.field == "n"));

    let plan = db
        .indexed_log("events", vec!["n".into()])
        .unwrap()
        .explain(&[filter.clone()])
        .await
        .unwrap();
    assert_eq!(plan.estimated_rows, 1);

    let dump = db
        .indexed_log("events", vec!["n".into()])
        .unwrap()
        .dump(Format::JsonLines, Vec::new())
        .await
        .unwrap();
    assert!(String::from_utf8(dump).unwrap().contains("\"n\":1"));

    let live = db
        .log("events")
        .unwrap()
        .next_live(Some(0.0), Duration::ZERO, &CancelToken::new())
        .await
        .unwrap();
    assert!(live.is_some());

    // A handle that names fields before any declaration still reads: the
    // manifest is absent, so the filter is a correct full scan and no write
    // is attempted.
    let unscanned = db
        .indexed_log("plain", vec!["n".into()])
        .unwrap()
        .range(LogRange {
            filters: vec![filter],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(unscanned.len(), 1);
    assert!(
        db.indexed_log("plain", vec!["n".into()])
            .unwrap()
            .indexes()
            .await
            .unwrap()
            .is_empty()
    );
}

async fn refuse_every_write(db: &Database) {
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
        db.vectors("v").unwrap().calibrate(10, 8).await,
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
        db.channel("c").unwrap().publish(&json!("no")).await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        db.lock("l").unwrap().acquire(false).await,
        Err(Error::ReadOnly)
    ));
    assert!(matches!(db.transaction().await, Err(Error::ReadOnly)));
    assert!(matches!(
        db.indexed_log("events", vec!["n".into()])
            .unwrap()
            .reindex(None)
            .await,
        Err(Error::ReadOnly)
    ));
}

#[cfg(unix)]
fn seal(dir: &Path, path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444)).unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
}

#[cfg(unix)]
fn unseal(dir: &Path, path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
}

#[tokio::test]
async fn a_sealed_file_reads_every_modality_in_both_read_only_modes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sealed.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;
    let before = snapshot(dir.path());
    let before_data = data_snapshot(dir.path());

    #[cfg(unix)]
    seal(dir.path(), &path);

    // A 0555 directory cannot accept SQLite's `-shm`/zero-length `-wal`
    // coordination files. The sealed mode is the supported open there, and it
    // creates nothing.
    let sealed = Database::open_sealed_read_only(text.clone()).await.unwrap();
    assert!(sealed.read_only());
    assert_modalities(&sealed).await;
    assert_encrypted_reads(&sealed).await;
    assert_indexed_log_reads(&sealed).await;
    refuse_every_write(&sealed).await;
    drop(sealed);
    assert_eq!(snapshot(dir.path()), before);

    // The default mode reports that it cannot take the shared snapshot; it
    // does not fall back to immutable.
    let error = Database::open_read_only(text.clone()).await.err().unwrap();
    assert!(matches!(error, Error::ReadOnlyUnavailable(_)), "{error}");

    // On media with a writable directory but a 0444 database, the ordinary
    // read-only connection can map its coordination sidecar and reads normally.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
    }
    let locked = Database::open_read_only(text).await.unwrap();
    assert_modalities(&locked).await;
    assert_encrypted_reads(&locked).await;
    assert_indexed_log_reads(&locked).await;
    refuse_every_write(&locked).await;
    drop(locked);
    assert_eq!(data_snapshot(dir.path()), before_data);

    #[cfg(unix)]
    unseal(dir.path(), &path);
}

#[tokio::test]
async fn an_expired_ttl_is_absent_without_a_cleanup_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ttl.db");
    let text = path.to_string_lossy().into_owned();
    let db = Database::open(text.clone()).await.unwrap();
    db.dict("ttl")
        .set("short", json!("lived"), Some(0.05))
        .await
        .unwrap();
    drop(db);
    std::thread::sleep(Duration::from_millis(120));
    let before = data_snapshot(dir.path());

    let read = Database::open_read_only(text).await.unwrap();
    assert!(matches!(
        read.dict("ttl").get("short").await,
        Err(Error::Missing(_))
    ));
    assert_eq!(
        read.dict("ttl")
            .fetch("short", json!("default"))
            .await
            .unwrap(),
        json!("default")
    );
    drop(read);
    assert_eq!(data_snapshot(dir.path()), before);
}

#[tokio::test]
async fn a_missing_file_is_not_found_and_memory_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.db");
    let error = Database::open_read_only(missing.to_string_lossy().into_owned())
        .await
        .err()
        .unwrap();
    assert!(matches!(error, Error::Io(ref io) if io.kind() == std::io::ErrorKind::NotFound));
    assert!(!missing.exists());

    let error = Database::open_read_only(":memory:".into())
        .await
        .err()
        .unwrap();
    assert!(matches!(error, Error::Invalid(_)));
    let error = Database::open_sealed_read_only(":memory:".into())
        .await
        .err()
        .unwrap();
    assert!(matches!(error, Error::Invalid(_)));
}

#[tokio::test]
async fn partial_foreign_historical_and_1x_schemas_are_refused_without_a_write() {
    async fn refused(path: &Path, expect_legacy: bool) {
        let before = data_snapshot(path.parent().unwrap());
        let error = Database::open_read_only(path.to_string_lossy().into_owned())
            .await
            .err()
            .unwrap();
        if expect_legacy {
            assert!(matches!(error, Error::LegacySchema(_)), "{error}");
        } else {
            assert!(matches!(error, Error::UnsupportedSchema(_)), "{error}");
        }
        assert_eq!(data_snapshot(path.parent().unwrap()), before);
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("partial.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;
    Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TABLE __beaver_edges__")
        .unwrap();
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
}

#[tokio::test]
async fn a_hot_journal_is_typed_and_the_file_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hot-journal.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;
    std::fs::write(format!("{}-journal", path.display()), b"hot").unwrap();
    let before = data_snapshot(dir.path());
    let error = Database::open_read_only(path.to_string_lossy().into_owned())
        .await
        .err()
        .unwrap();
    assert!(matches!(error, Error::HotJournal(_)), "{error}");
    assert_eq!(data_snapshot(dir.path()), before);
}

#[tokio::test]
async fn an_unusual_path_reads_in_both_modes() {
    let dir = tempfile::tempdir().unwrap();
    let odd = dir.path().join("odd % ? # space");
    std::fs::create_dir(&odd).unwrap();
    let path = odd.join("desk %?#.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;
    let before = data_snapshot(&odd);

    let locked = Database::open_read_only(text.clone()).await.unwrap();
    assert_eq!(locked.dict("sealed").get("first").await.unwrap(), json!(1));
    drop(locked);
    let sealed = Database::open_sealed_read_only(text).await.unwrap();
    assert_eq!(sealed.dict("sealed").get("first").await.unwrap(), json!(1));
    drop(sealed);
    assert_eq!(data_snapshot(&odd), before);
}

#[tokio::test]
async fn a_sidecar_of_the_wrong_type_is_a_typed_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wrong-sidecar.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;
    let wal = PathBuf::from(format!("{}-wal", path.display()));
    let _ = std::fs::remove_file(&wal);
    let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    std::fs::create_dir(&wal).unwrap();
    let before = digest(&path);
    let error = Database::open_read_only(text).await.err().unwrap();
    assert!(
        matches!(error, Error::ReadOnlyUnavailable(_) | Error::Sql(_)),
        "{error}"
    );
    assert_eq!(digest(&path), before);
}

#[tokio::test]
async fn a_2_5_shaped_archive_is_read_from_a_private_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;
    // Strip exactly the tables a 3.0 open added, leaving the 2.5 tables and
    // the 3.0 payload shape for dict/list. This is a shaped archive, not a
    // writer-produced 2.5 file; the wheel lane reads a real one.
    let raw = Connection::open(&path).unwrap();
    // The 2.5 core always creates this table; a 3.0 file does not.
    raw.execute_batch(
        "CREATE TABLE IF NOT EXISTS __beaver_manager_versions__(
             namespace TEXT PRIMARY KEY, version INTEGER NOT NULL DEFAULT 0)",
    )
    .unwrap();
    for table in [
        "__beaver_log_coverage__",
        "__beaver_sketch_state__",
        "__beaver_vector_calibration__",
        "__beaver_vector_config__",
        "__beaver_vector_nodes__",
    ] {
        raw.execute_batch(&format!("DROP TABLE IF EXISTS {table}"))
            .unwrap();
    }
    drop(raw);
    let before = data_snapshot(dir.path());

    let read = Database::open_read_only(text.clone()).await.unwrap();
    assert_eq!(read.dict("sealed").get("first").await.unwrap(), json!(1));
    assert_eq!(read.list("letters").get(0).await.unwrap(), json!("a"));
    drop(read);
    assert_eq!(data_snapshot(dir.path()), before);
    // The source never gained the 3.0 side tables.
    let raw = Connection::open(&path).unwrap();
    let state: bool = raw
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='__beaver_sketch_state__')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!state);
}

// ---------------------------------------------------------------------------
// Cross-process writers. The child is this same test binary, run with
// `--exact readonly_helper_writer --ignored`; it opens SQLite directly so the
// writer is a real second OS process, not a second handle in this one.
// ---------------------------------------------------------------------------

const HELPER_ENV: &str = "BEAVER_READONLY_HELPER";

fn insert_row(connection: &Connection, key: &str, value: &str) {
    connection
        .execute(
            "INSERT OR REPLACE INTO __beaver_dicts__(dict_name,key,value,expires_at)
             VALUES ('sealed', ?1, ?2, NULL)",
            rusqlite::params![key, value],
        )
        .unwrap();
}

#[test]
#[ignore]
fn readonly_helper_writer() {
    let Ok(mode) = std::env::var(HELPER_ENV) else {
        return;
    };
    let path = std::env::var("BEAVER_READONLY_PATH").unwrap();
    let key = std::env::var("BEAVER_READONLY_KEY").unwrap_or_else(|_| "second".into());
    let value = std::env::var("BEAVER_READONLY_VALUE").unwrap_or_else(|_| "2".into());
    eprintln!("helper {mode}: opening {path}");
    let connection = Connection::open(&path).unwrap();
    eprintln!("helper {mode}: opened");
    connection.busy_timeout(Duration::from_secs(20)).unwrap();
    connection
        .execute_batch("PRAGMA wal_autocheckpoint=0")
        .unwrap();
    match mode.as_str() {
        "commit" => insert_row(&connection, &key, &value),
        "hold" => {
            insert_row(&connection, &key, &value);
            std::io::stdout().write_all(b"ready\n").unwrap();
            std::io::stdout().flush().unwrap();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            insert_row(&connection, &key, "3");
        }
        "checkpoint" => {
            insert_row(&connection, &key, &value);
            let mode = std::env::var("BEAVER_READONLY_CHECKPOINT").unwrap();
            connection
                .execute_batch(&format!("PRAGMA wal_checkpoint({mode})"))
                .unwrap();
            std::io::stdout().write_all(b"ready\n").unwrap();
            std::io::stdout().flush().unwrap();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
        }
        "prewarm" => {
            eprintln!("helper {mode}: setting wal");
            let _: String = connection
                .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
                .unwrap();
            eprintln!("helper {mode}: wal set, printing ready");
            // The test harness captures `println!` unless `--nocapture` takes
            // effect, but a direct write to the OS stdout always reaches the
            // parent that spawned this helper.
            std::io::stdout().write_all(b"ready\n").unwrap();
            std::io::stdout().flush().unwrap();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
        }
        other => panic!("unknown helper mode {other}"),
    }
}

fn spawn_helper(mode: &str, path: &Path, extra: &[(&str, &str)]) -> Child {
    let exe = std::env::current_exe().unwrap();
    let mut command = Command::new(exe);
    command
        .args([
            "--exact",
            "readonly_helper_writer",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(HELPER_ENV, mode)
        .env("BEAVER_READONLY_PATH", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    for (key, value) in extra {
        command.env(key, value);
    }
    command.spawn().unwrap()
}

fn wait_ready(child: &mut Child) {
    eprintln!("parent: waiting for helper ready (pid {})", child.id());
    let stdout = child.stdout.take().expect("helper stdout");
    let mut lines = BufReader::new(stdout).lines();
    loop {
        match lines.next() {
            Some(Ok(line)) if line.trim() == "ready" => {
                // Keep draining in the background so the pipe never fills.
                std::thread::spawn(move || lines.for_each(|_| {}));
                return;
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => panic!("helper output: {error}"),
            None => panic!("helper exited before ready"),
        }
    }
}

fn release(mut child: Child) {
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"\n");
    }
    let status = child.wait().unwrap();
    assert!(status.success(), "helper writer failed: {status}");
}

#[tokio::test]
async fn a_writer_that_starts_after_open_is_visible_to_later_reads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("after.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;

    let read = Database::open_read_only(text.clone()).await.unwrap();
    assert_eq!(read.dict("sealed").get("first").await.unwrap(), json!(1));

    let child = spawn_helper(
        "commit",
        &path,
        &[
            ("BEAVER_READONLY_KEY", "second"),
            ("BEAVER_READONLY_VALUE", "2"),
        ],
    );
    release(child);
    assert_eq!(read.dict("sealed").get("second").await.unwrap(), json!(2));

    // A read transaction keeps the snapshot SQLite gave it on the first read.
    let session = read.session(Some(false)).await.unwrap();
    assert_eq!(
        session.dict("sealed").get("second").await.unwrap(),
        json!(2)
    );
    let child = spawn_helper(
        "commit",
        &path,
        &[
            ("BEAVER_READONLY_KEY", "third"),
            ("BEAVER_READONLY_VALUE", "3"),
        ],
    );
    release(child);
    assert!(matches!(
        session.dict("sealed").get("third").await,
        Err(Error::Missing(_))
    ));
    session.finish(false).await.unwrap();
    assert_eq!(read.dict("sealed").get("third").await.unwrap(), json!(3));
}

#[tokio::test]
async fn an_already_open_writer_is_safe_and_its_commit_stays_out_of_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("already.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;

    let mut writer = spawn_helper(
        "hold",
        &path,
        &[
            ("BEAVER_READONLY_KEY", "second"),
            ("BEAVER_READONLY_VALUE", "2"),
        ],
    );
    wait_ready(&mut writer);

    let read = Database::open_read_only(text).await.unwrap();
    assert_eq!(read.dict("sealed").get("second").await.unwrap(), json!(2));

    let session = read.session(Some(false)).await.unwrap();
    assert_eq!(
        session.dict("sealed").get("second").await.unwrap(),
        json!(2)
    );
    release(writer);
    assert!(matches!(
        session.dict("sealed").get("second").await,
        Ok(value) if value == json!(2)
    ));
    session.finish(false).await.unwrap();
    assert_eq!(read.dict("sealed").get("second").await.unwrap(), json!(3));
}

#[tokio::test]
async fn a_preopened_writer_with_a_zero_or_header_only_wal_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("prewarm.db");
    let text = path.to_string_lossy().into_owned();
    seed(&text).await;

    let mut writer = spawn_helper("prewarm", &path, &[]);
    wait_ready(&mut writer);
    let wal = PathBuf::from(format!("{}-wal", path.display()));
    assert!(wal.exists());
    assert!(std::fs::metadata(&wal).unwrap().len() <= 32);

    let read = Database::open_read_only(text).await.unwrap();
    assert_eq!(read.dict("sealed").get("first").await.unwrap(), json!(1));
    drop(read);
    release(writer);
}

#[tokio::test]
async fn full_and_truncate_checkpoints_are_read_with_a_live_writer() {
    for mode in ["FULL", "TRUNCATE"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{mode}.db"));
        let text = path.to_string_lossy().into_owned();
        seed(&text).await;

        let mut writer = spawn_helper(
            "checkpoint",
            &path,
            &[
                ("BEAVER_READONLY_KEY", "second"),
                ("BEAVER_READONLY_VALUE", "2"),
                ("BEAVER_READONLY_CHECKPOINT", mode),
            ],
        );
        wait_ready(&mut writer);

        let read = Database::open_read_only(text).await.unwrap();
        assert_eq!(read.dict("sealed").get("first").await.unwrap(), json!(1));
        assert_eq!(read.dict("sealed").get("second").await.unwrap(), json!(2));
        drop(read);
        release(writer);
    }
}
