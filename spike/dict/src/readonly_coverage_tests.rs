use super::{Database, Error, sidecar, uri_path};
use std::path::Path;

#[test]
fn the_immutable_uri_escapes_only_uri_structure() {
    let encoded = uri_path(Path::new("/srv/odd% ?#/desk.db")).unwrap();
    assert_eq!(encoded, "/srv/odd%25 %3F%23/desk.db");
    let uri = format!("file:{encoded}?immutable=1");
    assert_eq!(uri, "file:/srv/odd%25 %3F%23/desk.db?immutable=1");
}

#[test]
fn sidecars_are_missing_when_the_file_is_plain() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("plain.db");
    std::fs::write(&file, b"x").unwrap();
    assert_eq!(sidecar(&file, "-wal").unwrap(), None);
    std::fs::write(format!("{}-wal", file.display()), b"header").unwrap();
    assert_eq!(sidecar(&file, "-wal").unwrap(), Some(6));
}

#[tokio::test]
async fn a_read_only_memory_open_is_refused_before_sqlite() {
    let error = Database::open_read_only(":memory:".into())
        .await
        .err().unwrap();
    assert!(matches!(error, Error::Invalid(_)));
}

#[test]
fn read_only_errors_name_the_write_and_the_checkpoint_rule() {
    assert_eq!(
        Error::ReadOnly.to_string(),
        "database was opened read-only; writes are not allowed"
    );
    assert!(Error::PendingWal("x.db-wal (4152 bytes)".into())
        .to_string()
        .contains("checkpoint it with no live writer"));
    assert!(Error::HotJournal("x.db-journal (15 bytes)".into())
        .to_string()
        .contains("recover it with a writable open"));
}
