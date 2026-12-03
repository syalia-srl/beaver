//! Event delivery across independent processes.
//!
//! Each test starts the same test binary in a child process. The child opens
//! the shared file and either subscribes or emits; the parent proves the other
//! direction. The wire is the released `__beaver_pubsub_log__` table, so this
//! is the same path a second 2.5 or 3.0 process uses.

use beaver_dict::Database;
use serde_json::{Value, json};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tempfile::tempdir;

const LIMIT: Duration = Duration::from_secs(60);
const COUNT: usize = 5;

fn wait_for(mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(
            start.elapsed() < LIMIT,
            "the child process did not make progress"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct Worker(Option<Child>);

impl Worker {
    fn start(dir: &Path, role: &str) -> Self {
        Self(Some(
            Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", "events_worker", "--nocapture"])
                .env("BEAVER_EVENTS_DIR", dir)
                .env("BEAVER_EVENTS_ROLE", role)
                .env("BEAVER_EVENTS_COUNT", COUNT.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        ))
    }

    fn finish(mut self) -> String {
        let output = self.0.take().unwrap().wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "child exited with {}:\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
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

fn envelope(payload: Value) -> String {
    json!({
        "id": "worker",
        "event": "shared",
        "payload": payload,
        "timestamp": 1.0,
    })
    .to_string()
}

/// Child entry point. `listen` subscribes, writes `ready`, reads COUNT events
/// and writes them to `received.json`; `publish` waits for `start` and emits
/// COUNT events.
#[ignore = "child entry point; launched by the multiprocess tests"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_worker() {
    let Some(dir) = std::env::var_os("BEAVER_EVENTS_DIR").map(PathBuf::from) else {
        return;
    };
    let role = std::env::var("BEAVER_EVENTS_ROLE").unwrap();
    let count: usize = std::env::var("BEAVER_EVENTS_COUNT")
        .unwrap()
        .parse()
        .unwrap();
    let path = dir.join("shared.db");
    let db = Database::open_with_timeout(path.to_string_lossy().into_owned(), LIMIT)
        .await
        .unwrap();
    let events = db.events("shared").unwrap();

    match role.as_str() {
        "listen" => {
            let stream = events.subscribe().await.unwrap();
            std::fs::write(dir.join("ready"), "ready").unwrap();
            let mut received = Vec::new();
            for _ in 0..count {
                let payload = tokio::time::timeout(LIMIT, stream.next())
                    .await
                    .expect("the parent did not emit")
                    .unwrap()
                    .payload;
                received.push(payload);
            }
            let mut file = std::fs::File::create(dir.join("received.json")).unwrap();
            writeln!(file, "{}", json!(received)).unwrap();
        }
        "publish" => {
            wait_for(|| dir.join("start").exists());
            for index in 0..count {
                events
                    .emit_raw(&envelope(json!({"from": "child", "index": index})))
                    .await
                    .unwrap();
            }
        }
        other => panic!("unknown role: {other}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_process_emits_to_the_parent_listener() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("shared.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let sqlite = rusqlite::Connection::open(&path).unwrap();
    let insert = |stamp, payload| {
        sqlite
            .execute(
                "INSERT INTO __beaver_pubsub_log__ VALUES (?, '__events_shared__', ?)",
                rusqlite::params![stamp, envelope(payload)],
            )
            .unwrap();
    };
    insert(4_000_000_000.0, json!("before registration"));
    let stream = db.events("shared").unwrap().subscribe().await.unwrap();
    insert(4_000_000_001.0, json!("after registration"));
    assert_eq!(
        tokio::time::timeout(LIMIT, stream.next())
            .await
            .unwrap()
            .unwrap()
            .payload,
        json!("after registration"),
    );

    let child = Worker::start(directory.path(), "publish");
    std::fs::write(directory.path().join("start"), "go").unwrap();

    let mut received = Vec::new();
    for _ in 0..COUNT {
        received.push(
            tokio::time::timeout(LIMIT, stream.next())
                .await
                .expect("the child did not emit")
                .unwrap()
                .payload,
        );
    }
    child.finish();
    assert_eq!(
        received,
        (0..COUNT)
            .map(|index| json!({"from": "child", "index": index}))
            .collect::<Vec<_>>()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_parent_emits_to_a_child_listener() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("shared.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let events = db.events("shared").unwrap();

    let child = Worker::start(directory.path(), "listen");
    wait_for(|| directory.path().join("ready").exists());
    for index in 0..COUNT {
        events
            .emit_raw(&envelope(json!({"from": "parent", "index": index})))
            .await
            .unwrap();
    }
    child.finish();

    let received: Value = serde_json::from_str(
        &std::fs::read_to_string(directory.path().join("received.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        received,
        json!(
            (0..COUNT)
                .map(|index| json!({"from": "parent", "index": index}))
                .collect::<Vec<_>>()
        )
    );
}
