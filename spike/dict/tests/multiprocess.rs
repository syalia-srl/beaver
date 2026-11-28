use beaver_dict::{Database, Error};
use rusqlite::Connection;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(30);
const INCREMENTS: u64 = 40;

fn wait_for(mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(
            start.elapsed() < LIMIT,
            "child process did not make progress"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

struct Worker(Child);

impl Worker {
    fn start(dir: &Path, role: &str, id: usize) -> Self {
        Self(
            Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", "process_worker", "--nocapture"])
                .env("BEAVER_PROCESS_DIR", dir)
                .env("BEAVER_PROCESS_ROLE", role)
                .env("BEAVER_PROCESS_ID", id.to_string())
                .spawn()
                .unwrap(),
        )
    }

    fn finish(&mut self) {
        wait_for(|| match self.0.try_wait().unwrap() {
            Some(status) => {
                assert!(status.success(), "child exited with {status}");
                true
            }
            None => false,
        });
    }

    fn running(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if self.running() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn raw(path: &Path) -> Connection {
    let connection = Connection::open(path).unwrap();
    connection.busy_timeout(LIMIT).unwrap();
    connection
}

#[ignore = "child entry point; launched by the multiprocess tests"]
#[tokio::test(flavor = "current_thread")]
async fn process_worker() {
    let Some(dir) = std::env::var_os("BEAVER_PROCESS_DIR").map(PathBuf::from) else {
        return;
    };
    let role = std::env::var("BEAVER_PROCESS_ROLE").unwrap();
    let id = std::env::var("BEAVER_PROCESS_ID").unwrap();
    let path = dir.join("shared.db");
    std::fs::write(dir.join(format!("ready-{id}")), []).unwrap();
    wait_for(|| dir.join("start").exists());

    if matches!(role.as_str(), "increment" | "sqlite") {
        wait_for(|| dir.join("increments-start").exists());
    }
    if role == "sqlite" {
        let sql = raw(&path);
        for _ in 0..INCREMENTS {
            sql.execute_batch("BEGIN IMMEDIATE").unwrap();
            sql.execute(
                "UPDATE __beaver_dicts__ SET value=CAST(value AS INTEGER)+1
                 WHERE dict_name='shared' AND key='counter'",
                [],
            )
            .unwrap();
            sql.execute_batch("COMMIT").unwrap();
        }
        return;
    }

    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let dict = db.dict("shared");
    match role.as_str() {
        "init" => {
            for n in 0..10 {
                let key = format!("{id}-{n}");
                dict.set(&key, json!(n), None).await.unwrap();
                assert_eq!(dict.get(&key).await.unwrap(), n);
            }
        }
        "increment" => {
            for _ in 0..INCREMENTS {
                let tx = db.transaction().await.unwrap();
                let dict = tx.dict("shared");
                let value: u64 = dict.get_typed("counter").await.unwrap();
                tokio::task::yield_now().await;
                dict.set("counter", json!(value + 1), None).await.unwrap();
                tx.finish(true).await.unwrap();
            }
        }
        "hold" => {
            let tx = db.transaction().await.unwrap();
            tx.dict("shared")
                .set("counter", json!(999), None)
                .await
                .unwrap();
            tx.dict("shared")
                .set("uncommitted", json!(true), None)
                .await
                .unwrap();
            std::fs::write(dir.join("write-locked"), []).unwrap();
            // The parent kills this process with its transaction still open.
            std::future::pending::<()>().await;
        }
        "read" => {
            assert_eq!(dict.get("counter").await.unwrap(), 0);
            assert!(matches!(
                dict.get("uncommitted").await,
                Err(Error::Missing(_))
            ));
            assert_eq!(dict.fetch("counter", json!(null)).await.unwrap(), 0);
        }
        "write" => {
            std::fs::write(dir.join("write-started"), []).unwrap();
            dict.set("survived", json!(true), None).await.unwrap();
        }
        _ => panic!("unknown worker role"),
    }
}

#[test]
fn simultaneous_open_and_mixed_hot_key_increments() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let mut workers: Vec<_> = (0..8).map(|id| Worker::start(dir, "init", id)).collect();
    wait_for(|| (0..8).all(|id| dir.join(format!("ready-{id}")).exists()));
    std::fs::write(dir.join("start"), []).unwrap();
    workers.iter_mut().for_each(Worker::finish);

    let sql = raw(&dir.join("shared.db"));
    let journal: String = sql
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(journal, "wal");
    let rows: i64 = sql
        .query_row("SELECT count(*) FROM __beaver_dicts__", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 80);
    sql.execute(
        "INSERT INTO __beaver_dicts__ VALUES ('shared','counter','0',NULL)",
        [],
    )
    .unwrap();

    let mut workers: Vec<_> = (8..16)
        .map(|id| Worker::start(dir, if id < 14 { "increment" } else { "sqlite" }, id))
        .collect();
    wait_for(|| (8..16).all(|id| dir.join(format!("ready-{id}")).exists()));
    std::fs::write(dir.join("increments-start"), []).unwrap();
    workers.iter_mut().for_each(Worker::finish);
    let counter: String = sql
        .query_row(
            "SELECT value FROM __beaver_dicts__ WHERE key='counter'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(counter.parse::<u64>().unwrap(), 8 * INCREMENTS);
}

#[test]
fn reader_overlaps_writer_and_waiting_write_survives_crash() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    std::fs::write(dir.join("start"), []).unwrap();
    Worker::start(dir, "init", 0).finish();
    {
        let sql = raw(&dir.join("shared.db"));
        sql.execute(
            "INSERT INTO __beaver_dicts__ VALUES ('shared','counter','0',NULL)",
            [],
        )
        .unwrap();
    }
    let mut holder = Worker::start(dir, "hold", 1);
    wait_for(|| dir.join("write-locked").exists());
    Worker::start(dir, "read", 2).finish();

    let mut writer = Worker::start(dir, "write", 3);
    wait_for(|| dir.join("write-started").exists());
    // Outlast the old default while keeping the writer blocked.
    thread::sleep(Duration::from_millis(5300));
    assert!(
        writer.running(),
        "default write wait returned while the lock was held"
    );
    holder.0.kill().unwrap();
    assert!(!holder.0.wait().unwrap().success());
    writer.finish();

    let sql = raw(&dir.join("shared.db"));
    let integrity: String = sql
        .pragma_query_value(None, "integrity_check", |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let counter: String = sql
        .query_row(
            "SELECT value FROM __beaver_dicts__ WHERE key='counter'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(counter, "0");
    let rows: i64 = sql
        .query_row(
            "SELECT count(*) FROM __beaver_dicts__ WHERE key='survived' AND value='true'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1);
    let rows: i64 = sql
        .query_row(
            "SELECT count(*) FROM __beaver_dicts__ WHERE key='uncommitted'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn deferred_writer_waits_before_first_read_and_reports_stale_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.db").to_string_lossy().into_owned();
    let db = Database::open(path.clone()).await.unwrap();
    let peer = Database::open(path).await.unwrap();
    db.dict("d").set("k", json!(0), None).await.unwrap();

    let deferred = db.session(Some(false)).await.unwrap();
    let holder = peer.transaction().await.unwrap();
    holder.dict("d").set("k", json!(1), None).await.unwrap();
    let dict = deferred.dict("d");
    let mut write = Box::pin(dict.set("k", json!(2), None));
    assert!(
        tokio::time::timeout(Duration::from_millis(40), &mut write)
            .await
            .is_err()
    );
    holder.finish(true).await.unwrap();
    tokio::time::timeout(LIMIT, write).await.unwrap().unwrap();
    deferred.finish(true).await.unwrap();

    let deferred = db.session(Some(false)).await.unwrap();
    let dict = deferred.dict("d");
    assert_eq!(dict.get("k").await.unwrap(), 2);
    let holder = peer.transaction().await.unwrap();
    holder.dict("d").set("k", json!(3), None).await.unwrap();
    let mut upgrade = Box::pin(dict.set("k", json!(4), None));
    assert!(
        tokio::time::timeout(Duration::from_millis(40), &mut upgrade)
            .await
            .is_err()
    );
    holder.finish(false).await.unwrap();
    tokio::time::timeout(LIMIT, upgrade).await.unwrap().unwrap();
    deferred.finish(false).await.unwrap();

    let deferred = db.session(Some(false)).await.unwrap();
    let dict = deferred.dict("d");
    assert_eq!(dict.get("k").await.unwrap(), 2);
    peer.dict("d").set("k", json!(3), None).await.unwrap();
    assert_eq!(dict.get("k").await.unwrap(), 2);
    assert!(matches!(
        dict.set("k", json!(4), None).await,
        Err(Error::SnapshotConflict)
    ));
    deferred.finish(false).await.unwrap();
    assert_eq!(db.dict("d").get("k").await.unwrap(), 3);
}

#[tokio::test]
async fn standalone_deadline_and_expiry_cleanup_under_contention() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.db").to_string_lossy().into_owned();
    let db = Database::open(path.clone()).await.unwrap();
    let bounded = Database::open_with_timeout(path, Duration::from_millis(40))
        .await
        .unwrap();
    let dict = db.dict("d");
    dict.set("expiring", json!(0), Some(0.001)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;

    let holder = db.transaction().await.unwrap();
    holder
        .dict("d")
        .set("expiring", json!(1), None)
        .await
        .unwrap();
    let reader = bounded.dict("d");
    assert!(matches!(
        reader.set("blocked", json!(0), None).await,
        Err(Error::LockTimeout)
    ));
    let peer = Database::open(dir.path().join("shared.db").to_string_lossy().into_owned())
        .await
        .unwrap();
    let reader = peer.dict("d");
    let mut lookup = Box::pin(reader.fetch("expiring", json!("missing")));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut lookup)
            .await
            .is_err()
    );
    holder.finish(true).await.unwrap();
    assert_eq!(lookup.await.unwrap(), "missing");
    assert_eq!(dict.get("expiring").await.unwrap(), 1);
    assert!(!dict.contains("blocked").await.unwrap());
}
