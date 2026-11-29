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
const LIST_ITEMS: i64 = 160;
const QUEUE_ITEMS: usize = 40;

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

    if role == "queue-raw" {
        let sql = raw(&path);
        sql.execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS __beaver_priority_queues__(
               queue_name TEXT NOT NULL, priority REAL NOT NULL,
               timestamp REAL NOT NULL, data TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS idx_priority_queue_order
               ON __beaver_priority_queues__(queue_name, priority ASC, timestamp ASC);
             COMMIT;",
        )
        .unwrap();
        for n in 0..QUEUE_ITEMS {
            sql.execute(
                "INSERT INTO __beaver_priority_queues__ VALUES ('race', ?, 1, ?)",
                rusqlite::params![n as f64 * -0.25, json!(format!("{id}:{n}")).to_string()],
            )
            .unwrap();
        }
        return;
    }

    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let dict = db.dict("shared");
    let list = db.list("shared");
    match role.as_str() {
        "queue-put" => {
            let queue = db.queue("race").unwrap();
            for n in 0..QUEUE_ITEMS {
                queue
                    .put(json!(format!("{id}:{n}")), n as f64 * -0.25)
                    .await
                    .unwrap();
            }
        }
        "queue-get" => {
            let queue = db.queue("race").unwrap();
            let mut delivered = Vec::new();
            for _ in 0..QUEUE_ITEMS {
                delivered.push(
                    queue
                        .get_typed::<String>(true, Some(LIMIT))
                        .await
                        .unwrap()
                        .data,
                );
            }
            std::fs::write(dir.join(format!("delivered-{id}")), delivered.join("\n")).unwrap();
        }
        "queue-hold" => {
            let tx = db.transaction().await.unwrap();
            let queue = tx.queue("race").unwrap();
            assert_eq!(queue.get(false, None).await.unwrap().data, "committed");
            queue.put(json!("uncommitted"), -2.0).await.unwrap();
            std::fs::write(dir.join("queue-write-locked"), []).unwrap();
            std::future::pending::<()>().await;
        }
        "queue-cancel" => {
            let queue = db.queue("race").unwrap();
            assert_eq!(queue.peek().await.unwrap().unwrap().data, "committed");
            let mut dequeue = Box::pin(queue.get(true, None));
            tokio::select! {
                result = &mut dequeue => panic!("dequeue completed while writer held: {result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(80)) => {}
            }
            drop(dequeue);
            assert_eq!(queue.peek().await.unwrap().unwrap().data, "committed");
        }
        "init" => {
            for n in 0..10 {
                let key = format!("{id}-{n}");
                dict.set(&key, json!(n), None).await.unwrap();
                assert_eq!(dict.get(&key).await.unwrap(), n);
            }
        }
        "list-append" => {
            for item in 0..LIST_ITEMS {
                let tx = db.transaction().await.unwrap();
                let token = format!("{id}:{item}");
                tx.dict("ledger")
                    .set(&token, json!("queued"), None)
                    .await
                    .unwrap();
                tx.list("shared").push(json!(token)).await.unwrap();
                tx.finish(true).await.unwrap();
            }
        }
        "list-remove" => {
            let tail = id.parse::<usize>().unwrap() % 2 == 0;
            for _ in 0..LIST_ITEMS {
                let tx = db.transaction().await.unwrap();
                let queue = tx.list("shared");
                let value = if tail {
                    queue.pop().await
                } else {
                    queue.deque().await
                }
                .unwrap()
                .unwrap();
                let token = value.as_str().unwrap();
                let ledger = tx.dict("ledger");
                assert_eq!(ledger.get(token).await.unwrap(), "queued");
                ledger.set(token, json!("removed"), None).await.unwrap();
                tx.finish(true).await.unwrap();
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
            tx.list("shared").clear().await.unwrap();
            tx.list("shared").push(json!("uncommitted")).await.unwrap();
            std::fs::write(dir.join("write-locked"), []).unwrap();
            // The parent kills this process with its transaction still open.
            std::future::pending::<()>().await;
        }
        "read" => {
            assert_eq!(dict.get("counter").await.unwrap(), 0);
            assert_eq!(list.get(-1).await.unwrap(), "committed");
            assert!(matches!(
                dict.get("uncommitted").await,
                Err(Error::Missing(_))
            ));
            assert_eq!(dict.fetch("counter", json!(null)).await.unwrap(), 0);
        }
        "write" => {
            std::fs::write(dir.join("write-started"), []).unwrap();
            let tx = db.transaction().await.unwrap();
            tx.dict("shared")
                .set("survived", json!(true), None)
                .await
                .unwrap();
            tx.list("shared").push(json!("survived")).await.unwrap();
            tx.finish(true).await.unwrap();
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
            r#"INSERT INTO __beaver_lists__ VALUES ('shared','V','"committed"')"#,
            [],
        )
        .unwrap();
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
    let mut rows = sql
        .prepare("SELECT item_value FROM __beaver_lists__ ORDER BY item_order")
        .unwrap();
    let values = rows
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(values, [r#""committed""#, r#""survived""#]);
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

#[test]
fn simultaneous_mixed_bootstrap_append_and_removal_account_for_each_item() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let mut producers: Vec<_> = (0..4)
        .map(|id| Worker::start(dir, "list-append", id))
        .collect();
    wait_for(|| (0..4).all(|id| dir.join(format!("ready-{id}")).exists()));
    std::fs::write(dir.join("start"), []).unwrap();
    producers.iter_mut().for_each(Worker::finish);

    let sql = raw(&dir.join("shared.db"));
    let queued: i64 = sql
        .query_row(
            "SELECT count(*) FROM __beaver_lists__ WHERE list_name='shared'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(queued, 4 * LIST_ITEMS);
    let mut consumers: Vec<_> = (4..8)
        .map(|id| Worker::start(dir, "list-remove", id))
        .collect();
    consumers.iter_mut().for_each(Worker::finish);
    let queued: i64 = sql
        .query_row(
            "SELECT count(*) FROM __beaver_lists__ WHERE list_name='shared'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let removed: i64 = sql.query_row(r#"SELECT count(*) FROM __beaver_dicts__ WHERE dict_name='ledger' AND value='"removed"'"#, [], |r| r.get(0)).unwrap();
    assert_eq!(queued, 0);
    assert_eq!(removed, 4 * LIST_ITEMS);
}

#[test]
fn queue_process_race_and_crash_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let roles = [
        "queue-raw",
        "queue-put",
        "queue-put",
        "queue-get",
        "queue-get",
        "queue-get",
    ];
    let mut workers: Vec<_> = roles
        .iter()
        .enumerate()
        .map(|(id, role)| Worker::start(dir, role, id))
        .collect();
    wait_for(|| (0..roles.len()).all(|id| dir.join(format!("ready-{id}")).exists()));
    std::fs::write(dir.join("start"), []).unwrap();
    workers.iter_mut().for_each(Worker::finish);
    let mut delivered = Vec::new();
    for id in 3..6 {
        let output = std::fs::read_to_string(dir.join(format!("delivered-{id}"))).unwrap();
        delivered.extend(output.lines().map(str::to_owned));
    }
    delivered.sort();
    let mut expected: Vec<_> = (0..3)
        .flat_map(|id| (0..QUEUE_ITEMS).map(move |n| format!("{id}:{n}")))
        .collect();
    expected.sort();
    assert_eq!(delivered, expected);

    let path = dir.join("shared.db");
    let sql = raw(&path);
    assert_eq!(
        sql.query_row(
            "SELECT count(*) FROM __beaver_priority_queues__",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    sql.execute(
        "INSERT INTO __beaver_priority_queues__ VALUES ('race', 0, 1, ?)",
        [json!("committed").to_string()],
    )
    .unwrap();
    drop(sql);

    let mut holder = Worker::start(dir, "queue-hold", 6);
    wait_for(|| dir.join("queue-write-locked").exists());
    Worker::start(dir, "queue-cancel", 7).finish();
    holder.0.kill().unwrap();
    assert!(!holder.0.wait().unwrap().success());
    let db = raw(&path);
    assert_eq!(
        db.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert_eq!(
        db.query_row("SELECT data FROM __beaver_priority_queues__", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        json!("committed").to_string()
    );
}
