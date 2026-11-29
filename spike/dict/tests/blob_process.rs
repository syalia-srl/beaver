use beaver_dict::{Database, Error};
use rusqlite::Connection;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

const LIMIT: Duration = Duration::from_secs(30);
const WRITERS: usize = 4;
const KEYS: usize = 25;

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
                .args(["--ignored", "--exact", "blob_process_worker", "--nocapture"])
                .env("BEAVER_BLOB_DIR", dir)
                .env("BEAVER_BLOB_ROLE", role)
                .env("BEAVER_BLOB_ID", id.to_string())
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

fn payload(id: usize, key: usize) -> Vec<u8> {
    let mut data = format!("writer-{id}-key-{key}-").into_bytes();
    data.extend((0..4096).map(|n| (n % 251) as u8));
    data
}

fn marker(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

#[ignore = "child entry point; launched by the blob process tests"]
#[tokio::test(flavor = "current_thread")]
async fn blob_process_worker() {
    let Some(dir) = std::env::var_os("BEAVER_BLOB_DIR").map(PathBuf::from) else {
        return;
    };
    let role = std::env::var("BEAVER_BLOB_ROLE").unwrap();
    let id: usize = std::env::var("BEAVER_BLOB_ID").unwrap().parse().unwrap();
    let path = dir.join("shared.db");
    match role.as_str() {
        "writer" => {
            let db = Database::open_with_timeout(
                path.to_str().unwrap().into(),
                Duration::from_secs(20),
            )
            .await
            .unwrap();
            let store = db.blob("files").unwrap();
            for key in 0..KEYS {
                store
                    .put_raw(format!("w{id}-{key}"), payload(id, key), None)
                    .await
                    .unwrap();
            }
        }
        "holder" => {
            let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
            let tx = db.transaction().await.unwrap();
            tx.blob("files")
                .unwrap()
                .put_raw("held".into(), b"held".to_vec(), None)
                .await
                .unwrap();
            fs::write(marker(&dir, "held"), b"ready").unwrap();
            thread::sleep(Duration::from_secs(2));
            tx.finish(true).await.unwrap();
        }
        "timeout" => {
            let db = Database::open_with_timeout(
                path.to_str().unwrap().into(),
                Duration::from_millis(100),
            )
            .await
            .unwrap();
            let store = db.blob("files").unwrap();
            let outcome = match store.put_raw("blocked".into(), vec![1], None).await {
                Err(Error::LockTimeout) => "LOCK_TIMEOUT",
                Ok(()) => "WROTE",
                Err(error) => panic!("unexpected error: {error}"),
            };
            fs::write(marker(&dir, "timeout"), outcome).unwrap();
        }
        "killed" => {
            let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
            let tx = db.transaction().await.unwrap();
            tx.blob("files")
                .unwrap()
                .put_raw("torn".into(), vec![7; 1 << 20], None)
                .await
                .unwrap();
            fs::write(marker(&dir, "torn"), b"ready").unwrap();
            thread::sleep(Duration::from_secs(60));
            tx.finish(true).await.unwrap();
        }
        other => panic!("unknown role: {other}"),
    }
}

#[tokio::test]
async fn concurrent_writers_keep_every_row() {
    let directory = tempdir().unwrap();
    let mut writers = (0..WRITERS)
        .map(|id| Worker::start(directory.path(), "writer", id))
        .collect::<Vec<_>>();
    for writer in &mut writers {
        writer.finish();
    }

    let db = Database::open(directory.path().join("shared.db").to_str().unwrap().into())
        .await
        .unwrap();
    let store = db.blob("files").unwrap();
    assert_eq!(store.count().await.unwrap(), (WRITERS * KEYS) as u64);
    for id in 0..WRITERS {
        for key in 0..KEYS {
            assert_eq!(
                store.get(&format!("w{id}-{key}")).await.unwrap(),
                payload(id, key)
            );
        }
    }
    let raw = Connection::open(directory.path().join("shared.db")).unwrap();
    let integrity: String = raw
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}

#[tokio::test]
async fn a_killed_writer_leaves_no_torn_row() {
    let directory = tempdir().unwrap();
    let mut child = Worker::start(directory.path(), "killed", 0);
    wait_for(|| marker(directory.path(), "torn").exists());
    let pid = child.0.id();
    let status = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let _ = child.0.wait();

    let db = Database::open(directory.path().join("shared.db").to_str().unwrap().into())
        .await
        .unwrap();
    let store = db.blob("files").unwrap();
    assert!(!store.contains("torn").await.unwrap());
    assert_eq!(store.count().await.unwrap(), 0);
    let raw = Connection::open(directory.path().join("shared.db")).unwrap();
    let integrity: String = raw
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}

#[tokio::test]
async fn a_waiting_writer_times_out_and_then_succeeds() {
    let directory = tempdir().unwrap();
    let mut holder = Worker::start(directory.path(), "holder", 0);
    wait_for(|| marker(directory.path(), "held").exists());

    let mut blocked = Worker::start(directory.path(), "timeout", 1);
    blocked.finish();
    assert_eq!(
        fs::read_to_string(marker(directory.path(), "timeout")).unwrap(),
        "LOCK_TIMEOUT"
    );

    holder.finish();
    let db = Database::open(directory.path().join("shared.db").to_str().unwrap().into())
        .await
        .unwrap();
    let store = db.blob("files").unwrap();
    assert_eq!(store.get("held").await.unwrap(), b"held");
    store
        .put_raw("blocked".into(), vec![1], None)
        .await
        .unwrap();
    assert_eq!(store.get("blocked").await.unwrap(), vec![1]);
}
