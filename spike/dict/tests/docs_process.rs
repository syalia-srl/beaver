use beaver_dict::{Database, DocQuery, Error};
use rusqlite::Connection;
use serde_json::json;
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
const DOCUMENTS: usize = 25;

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
                .args(["--ignored", "--exact", "docs_process_worker", "--nocapture"])
                .env("BEAVER_DOCS_DIR", dir)
                .env("BEAVER_DOCS_ROLE", role)
                .env("BEAVER_DOCS_ID", id.to_string())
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

fn body(id: usize, document: usize) -> String {
    json!({
        "title": format!("writer-{id}-document-{document}"),
        "body": {"text": format!("alpha payload {id} {document}"), "n": document},
        "tags": ["alpha", format!("w{id}")],
    })
    .to_string()
}

fn marker(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

#[ignore = "child entry point; launched by the document process tests"]
#[tokio::test(flavor = "current_thread")]
async fn docs_process_worker() {
    let Some(dir) = std::env::var_os("BEAVER_DOCS_DIR").map(PathBuf::from) else {
        return;
    };
    let role = std::env::var("BEAVER_DOCS_ROLE").unwrap();
    let id: usize = std::env::var("BEAVER_DOCS_ID").unwrap().parse().unwrap();
    let path = dir.join("shared.db");
    match role.as_str() {
        "writer" => {
            let db =
                Database::open_with_timeout(path.to_str().unwrap().into(), Duration::from_secs(20))
                    .await
                    .unwrap();
            let docs = db.docs("notes").unwrap();
            for document in 0..DOCUMENTS {
                docs.index_raw(format!("w{id}-{document}"), body(id, document), true, true)
                    .await
                    .unwrap();
            }
        }
        "holder" => {
            let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
            let tx = db.transaction().await.unwrap();
            tx.docs("notes")
                .unwrap()
                .index_raw("held".into(), body(0, 0), true, true)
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
            let docs = db.docs("notes").unwrap();
            let outcome = match docs
                .index_raw("blocked".into(), body(0, 1), true, true)
                .await
            {
                Err(Error::LockTimeout) => "LOCK_TIMEOUT",
                Ok(()) => "WROTE",
                Err(error) => panic!("unexpected error: {error}"),
            };
            fs::write(marker(&dir, "timeout"), outcome).unwrap();
        }
        "killed" => {
            let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
            let tx = db.transaction().await.unwrap();
            tx.docs("notes")
                .unwrap()
                .index_raw("torn".into(), body(0, 2), true, true)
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
async fn concurrent_writers_keep_every_document_and_index_row() {
    let directory = tempdir().unwrap();
    let mut writers = (0..WRITERS)
        .map(|id| Worker::start(directory.path(), "writer", id))
        .collect::<Vec<_>>();
    for writer in &mut writers {
        writer.finish();
    }

    let path = directory.path().join("shared.db");
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    let docs = db.docs("notes").unwrap();
    assert_eq!(docs.count().await.unwrap(), (WRITERS * DOCUMENTS) as u64);
    for id in 0..WRITERS {
        for document in 0..DOCUMENTS {
            let doc = docs.get_raw(&format!("w{id}-{document}")).await.unwrap();
            assert_eq!(doc.body, body(id, document));
        }
    }
    let hits = docs
        .query_raw(DocQuery {
            fts: Some("alpha".into()),
            ..DocQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(hits.len(), WRITERS * DOCUMENTS);

    let raw = Connection::open(&path).unwrap();
    let integrity: String = raw
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let fts: i64 = raw
        .query_row("SELECT count(*) FROM __beaver_fts_index__", [], |row| {
            row.get(0)
        })
        .unwrap();
    // Each document indexes title, body.text and two tag items.
    assert_eq!(fts, (WRITERS * DOCUMENTS * 4) as i64);
}

#[tokio::test]
async fn a_killed_writer_leaves_no_torn_document() {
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

    let path = directory.path().join("shared.db");
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    let docs = db.docs("notes").unwrap();
    assert!(matches!(docs.get_raw("torn").await, Err(Error::Missing(_))));
    assert_eq!(docs.count().await.unwrap(), 0);
    let raw = Connection::open(&path).unwrap();
    let integrity: String = raw
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let fts: i64 = raw
        .query_row("SELECT count(*) FROM __beaver_fts_index__", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(fts, 0);
    let trigrams: i64 = raw
        .query_row("SELECT count(*) FROM __beaver_trigrams__", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(trigrams, 0);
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
    let path = directory.path().join("shared.db");
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    let docs = db.docs("notes").unwrap();
    assert_eq!(docs.get_raw("held").await.unwrap().body, body(0, 0));
    docs.index_raw("blocked".into(), body(0, 1), true, true)
        .await
        .unwrap();
    assert_eq!(docs.get_raw("blocked").await.unwrap().body, body(0, 1));
}
