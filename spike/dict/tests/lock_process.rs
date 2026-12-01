use beaver_dict::{Database, LockOptions};
use rusqlite::Connection;
use serde_json::json;
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

const LIMIT: Duration = Duration::from_secs(60);
const WORKERS: usize = 4;
const ROUNDS: i64 = 5;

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

fn named_rows(path: &Path, name: &str) -> i64 {
    let connection = Connection::open(path).unwrap();
    connection.busy_timeout(LIMIT).unwrap();
    connection
        .query_row(
            "SELECT count(*) FROM __beaver_lock_waiters__ WHERE lock_name=?",
            [name],
            |row| row.get(0),
        )
        .unwrap()
}

struct Worker(Option<Child>);

impl Worker {
    fn start(dir: &Path, role: &str, id: usize) -> Self {
        Self(Some(
            Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", "lock_worker", "--nocapture"])
                .env("BEAVER_LOCK_DIR", dir)
                .env("BEAVER_LOCK_ROLE", role)
                .env("BEAVER_LOCK_ID", id.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        ))
    }

    fn finish(mut self) {
        let output = self.0.take().unwrap().wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "child exited with {}:\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut()
            && child.try_wait().unwrap().is_none()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Child entry point. Each role opens the shared file, waits for `start`, and
/// exits non-zero when another process is inside the critical section.
#[ignore = "child entry point; launched by the multiprocess tests"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lock_worker() {
    let Some(dir) = std::env::var_os("BEAVER_LOCK_DIR").map(PathBuf::from) else {
        return;
    };
    let role = std::env::var("BEAVER_LOCK_ROLE").unwrap();
    let path = dir.join("shared.db");
    wait_for(|| dir.join("start").exists());
    let db = Database::open_with_timeout(path.to_string_lossy().into_owned(), LIMIT)
        .await
        .unwrap();

    match role.as_str() {
        "contend" => {
            let counter = db.dict("counter");
            for _ in 0..ROUNDS {
                let lock = db
                    .lock_with(
                        "shared",
                        LockOptions {
                            timeout: Some(LIMIT),
                            lock_ttl: LIMIT,
                            poll_interval: Duration::from_millis(2),
                        },
                    )
                    .unwrap();
                assert!(lock.acquire(true).await.unwrap());
                let marker = dir.join("inside");
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&marker)
                {
                    Ok(mut file) => {
                        writeln!(file, "{}", std::process::id()).unwrap();
                    }
                    Err(error) => {
                        eprintln!("two holders inside the lock: {error}");
                        std::process::exit(3);
                    }
                }
                let value: i64 = counter.get_typed("n").await.unwrap();
                tokio::time::sleep(Duration::from_millis(3)).await;
                counter.set("n", json!(value + 1), None).await.unwrap();
                std::fs::remove_file(&marker).unwrap();
                lock.release().await.unwrap();
            }
        }
        "crash" => {
            let lock = db
                .lock_with(
                    "crash",
                    LockOptions {
                        lock_ttl: Duration::from_millis(150),
                        ..LockOptions::default()
                    },
                )
                .unwrap();
            assert!(lock.acquire(false).await.unwrap());
            std::fs::write(dir.join("crash-ready"), []).unwrap();
            // Exit without releasing, as a killed holder would.
            std::process::exit(0);
        }
        "cancel" => {
            let lock = db
                .lock_with(
                    "cancel",
                    LockOptions {
                        timeout: Some(LIMIT),
                        poll_interval: Duration::from_millis(2),
                        ..LockOptions::default()
                    },
                )
                .unwrap();
            let mut pending = Box::pin(lock.acquire(true));
            tokio::select! {
                result = &mut pending => panic!("acquire completed while held: {result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(120)) => {}
            }
            drop(pending);
            // Give the drop guard's cleanup task time to remove the row.
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        other => panic!("unknown role {other}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn independent_processes_admit_one_holder_at_a_time() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("shared.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    db.dict("counter").set("n", json!(0), None).await.unwrap();

    let mut workers = Vec::new();
    for id in 0..WORKERS {
        workers.push(Worker::start(directory.path(), "contend", id));
    }
    std::fs::write(directory.path().join("start"), []).unwrap();
    for worker in workers {
        worker.finish();
    }

    let value: i64 = db.dict("counter").get_typed("n").await.unwrap();
    assert_eq!(value, WORKERS as i64 * ROUNDS);
    assert!(!directory.path().join("inside").exists());
    assert_eq!(named_rows(&path, "shared"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_holder_process_does_not_block_the_next() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("shared.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let worker = Worker::start(directory.path(), "crash", 0);
    std::fs::write(directory.path().join("start"), []).unwrap();
    wait_for(|| directory.path().join("crash-ready").exists());
    worker.finish();
    assert_eq!(named_rows(&path, "crash"), 1);

    tokio::time::sleep(Duration::from_millis(300)).await;
    let next = db
        .lock_with(
            "crash",
            LockOptions {
                timeout: Some(Duration::from_secs(5)),
                ..LockOptions::default()
            },
        )
        .unwrap();
    assert!(next.acquire(true).await.unwrap());
    next.release().await.unwrap();
    assert_eq!(named_rows(&path, "crash"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_waiter_process_leaves_no_row() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("shared.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let holder = db.lock("cancel").unwrap();
    assert!(holder.acquire(false).await.unwrap());

    let worker = Worker::start(directory.path(), "cancel", 0);
    std::fs::write(directory.path().join("start"), []).unwrap();
    wait_for(|| named_rows(&path, "cancel") == 2);
    worker.finish();
    assert_eq!(named_rows(&path, "cancel"), 1);
    holder.release().await.unwrap();
    let next = db
        .lock_with(
            "cancel",
            LockOptions {
                timeout: Some(Duration::from_secs(5)),
                ..LockOptions::default()
            },
        )
        .unwrap();
    assert!(next.acquire(true).await.unwrap());
    next.release().await.unwrap();
    assert_eq!(named_rows(&path, "cancel"), 0);
}
