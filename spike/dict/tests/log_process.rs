use beaver_dict::{Database, Error, LogRange};
use rusqlite::{Connection, params};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(30);
const RUST_ITEMS: usize = 40;
const BATCH_ITEMS: usize = 25;
const RAW_ITEMS: usize = 40;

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
                .env("BEAVER_LOG_PROCESS_DIR", dir)
                .env("BEAVER_LOG_PROCESS_ROLE", role)
                .env("BEAVER_LOG_PROCESS_ID", id.to_string())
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

#[ignore = "child entry point; launched by the log process tests"]
#[tokio::test(flavor = "current_thread")]
async fn process_worker() {
    let Some(dir) = std::env::var_os("BEAVER_LOG_PROCESS_DIR").map(PathBuf::from) else {
        return;
    };
    let role = std::env::var("BEAVER_LOG_PROCESS_ROLE").unwrap();
    let id: usize = std::env::var("BEAVER_LOG_PROCESS_ID")
        .unwrap()
        .parse()
        .unwrap();
    let path = dir.join("shared.db");
    std::fs::write(dir.join(format!("ready-{id}")), []).unwrap();
    wait_for(|| dir.join("start").exists());

    if role == "raw-writer" {
        let sql = raw(&path);
        for n in 0..RAW_ITEMS {
            sql.execute(
                "INSERT INTO __beaver_logs__ (log_name, timestamp, data) VALUES ('race', ?, ?)",
                params![
                    7000.0 + id as f64 * 1000.0 + n as f64 * 0.001,
                    json!({"raw": id, "n": n}).to_string()
                ],
            )
            .unwrap();
        }
        return;
    }

    if role == "timeout" {
        let log = Database::open_with_timeout(
            path.to_string_lossy().into_owned(),
            Duration::from_millis(150),
        )
        .await
        .unwrap()
        .log("race")
        .unwrap();
        assert!(matches!(
            log.append_at(json!({"timeout": true}), Some(3.0)).await,
            Err(Error::LockTimeout)
        ));
        return;
    }

    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    match role.as_str() {
        "rust-writer" => {
            let log = db.indexed_log("race", vec!["writer".into()]).unwrap();
            for n in 0..RUST_ITEMS {
                log.append_at(json!({"writer": id, "n": n}), Some(5000.0))
                    .await
                    .unwrap();
            }
        }
        "batch-writer" => {
            let log = db.indexed_log("race", vec!["writer".into()]).unwrap();
            let entries = (0..BATCH_ITEMS)
                .map(|n| (Some(6000.0), json!({"writer": id, "n": n})))
                .collect();
            log.append_batch(entries).await.unwrap();
        }
        "hold" => {
            let tx = db.transaction().await.unwrap();
            tx.indexed_log("race", vec!["actor".into()])
                .unwrap()
                .append_at(json!({"actor": "held"}), Some(2.0))
                .await
                .unwrap();
            std::fs::write(dir.join("log-write-held"), []).unwrap();
            std::future::pending::<()>().await;
        }
        "read" => {
            let count = db.log("race").unwrap().count().await.unwrap();
            std::fs::write(dir.join(format!("read-{id}")), count.to_string()).unwrap();
        }
        _ => panic!("unknown worker role"),
    }
}

#[tokio::test]
async fn equal_timestamps_across_rust_batch_and_raw_producers() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let path = dir.join("shared.db");
    {
        let db = Database::open(path.to_string_lossy().into_owned())
            .await
            .unwrap();
        db.log("race").unwrap().count().await.unwrap();
    }

    let roles: Vec<(&str, usize)> = (0..4)
        .map(|id| ("rust-writer", id))
        .chain((4..6).map(|id| ("batch-writer", id)))
        .chain((6..8).map(|id| ("raw-writer", id)))
        .collect();
    let mut workers: Vec<_> = roles
        .iter()
        .map(|(role, id)| Worker::start(dir, role, *id))
        .collect();
    wait_for(|| (0..8).all(|id| dir.join(format!("ready-{id}")).exists()));
    std::fs::write(dir.join("start"), []).unwrap();
    workers.iter_mut().for_each(Worker::finish);

    let expected = 4 * RUST_ITEMS + 2 * BATCH_ITEMS + 2 * RAW_ITEMS;
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let log = db.log("race").unwrap();
    assert_eq!(log.count().await.unwrap(), expected as u64);
    let items = log.range(LogRange::new()).await.unwrap();
    let timestamps: Vec<f64> = items.iter().map(|item| item.timestamp).collect();
    assert!(
        timestamps.windows(2).all(|pair| pair[0] < pair[1]),
        "equal colliding timestamps must stay unique across processes"
    );

    let mut identities = std::collections::BTreeSet::new();
    for item in &items {
        let identity = if let Some(writer) = item.data.get("writer") {
            format!("{writer}:{}", item.data["n"])
        } else if let Some(raw) = item.data.get("raw") {
            format!("{raw}:{}", item.data["n"])
        } else {
            panic!("unexpected payload {}", item.data)
        };
        assert!(identities.insert(identity));
    }
    assert_eq!(identities.len(), expected);

    let sql = raw(&path);
    let stored: i64 = sql
        .query_row(
            "SELECT count(*) FROM __beaver_logs__ WHERE log_name='race'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let distinct: i64 = sql
        .query_row(
            "SELECT count(DISTINCT timestamp) FROM __beaver_logs__ WHERE log_name='race'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, expected as i64);
    assert_eq!(distinct, expected as i64);
    let integrity: String = sql
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}

#[tokio::test]
async fn killed_writer_rolls_back_rows_and_index_and_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let path = dir.join("shared.db");
    {
        let db = Database::open(path.to_string_lossy().into_owned())
            .await
            .unwrap();
        db.log("race")
            .unwrap()
            .append_at(json!({"committed": true}), Some(1.0))
            .await
            .unwrap();
    }
    std::fs::write(dir.join("start"), []).unwrap();

    let mut holder = Worker::start(dir, "hold", 0);
    wait_for(|| dir.join("log-write-held").exists());
    {
        let db = Database::open(path.to_string_lossy().into_owned())
            .await
            .unwrap();
        let log = db.log("race").unwrap();
        assert_eq!(log.count().await.unwrap(), 1);
        let rows = log.range(LogRange::new()).await.unwrap();
        assert_eq!(rows[0].data, json!({"committed": true}));
    }
    holder.0.kill().unwrap();
    assert!(!holder.0.wait().unwrap().success());

    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let log = db.indexed_log("race", vec!["actor".into()]).unwrap();
    assert_eq!(log.count().await.unwrap(), 1);
    let indexes = log.indexes().await.unwrap();
    assert_eq!(indexes.len(), 1);
    assert!(!indexes[0].complete);
    assert_eq!(indexes[0].rows, 0, "the killed index write rolled back");
    log.append_at(json!({"actor": "after"}), Some(4.0))
        .await
        .unwrap();
    assert_eq!(log.count().await.unwrap(), 2);

    let sql = raw(&path);
    let integrity: String = sql
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let held: i64 = sql
        .query_row(
            "SELECT count(*) FROM __beaver_logs__ WHERE log_name='race' AND data LIKE '%held%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(held, 0);
}

#[tokio::test]
async fn transaction_timeout_and_dropped_append_recover() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let path = dir.join("shared.db");
    {
        let db = Database::open(path.to_string_lossy().into_owned())
            .await
            .unwrap();
        db.log("race").unwrap().count().await.unwrap();
    }
    std::fs::write(dir.join("start"), []).unwrap();

    let mut holder = Worker::start(dir, "hold", 0);
    wait_for(|| dir.join("log-write-held").exists());
    let mut timeout = Worker::start(dir, "timeout", 1);
    timeout.finish();

    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let log = db.log("race").unwrap();
    let mut append = Box::pin(log.append_at(json!({"dropped": true}), Some(5.0)));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut append)
            .await
            .is_err()
    );
    drop(append);
    holder.0.kill().unwrap();
    assert!(!holder.0.wait().unwrap().success());
    tokio::time::timeout(LIMIT, log.append_at(json!({"ok": true}), Some(6.0)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(log.count().await.unwrap(), 1);

    let sql = raw(&path);
    let integrity: String = sql
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}
