use super::{Database, Error, sidecar, uri_path};
use std::path::Path;

#[test]
fn the_sealed_uri_escapes_only_uri_structure() {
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
async fn read_only_memory_opens_are_refused_before_sqlite() {
    for error in [
        Database::open_read_only(":memory:".into()).await.err(),
        Database::open_sealed_read_only(":memory:".into())
            .await
            .err(),
    ] {
        assert!(matches!(error, Some(Error::Invalid(_))));
    }
}

#[test]
fn read_only_errors_name_the_failure_and_the_escape_hatch() {
    assert_eq!(
        Error::ReadOnly.to_string(),
        "database was opened read-only; writes are not allowed"
    );
    let unavailable = Error::ReadOnlyUnavailable("database is locked".into()).to_string();
    assert!(unavailable.contains("open_sealed_read_only"));
    assert!(unavailable.contains("consistent snapshot"));
    assert!(
        Error::HotJournal("x.db-journal needs recovery".into())
            .to_string()
            .contains("recover it with a writable open")
    );
}
