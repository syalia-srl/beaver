use super::{
    Database, Error, LEGACY_25_TABLES, open_failure, open_snapshot, read_only_failure, sidecar,
    uri_path,
};
use crate::sketch_format::{HEADER_BYTES, Shape};
use crate::{Sketch, SketchOptions};
use rusqlite::Connection;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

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

fn legacy_payload(capacity: u64, error_rate: f32) -> Vec<u8> {
    let shape = Shape::legacy(capacity, error_rate).unwrap();
    let mut sketch =
        Sketch::from_legacy(capacity, error_rate, &vec![0u8; shape.payload_bytes()]).unwrap();
    sketch.add(b"member");
    sketch.to_bytes()[HEADER_BYTES..].to_vec()
}

fn two_five_archive(path: &Path, capacity: u64, error_rate: f32) -> Vec<u8> {
    let payload = legacy_payload(capacity, error_rate);
    let raw = Connection::open(path).unwrap();
    // Drop only the tables a 3.0 open added. The FTS5 virtual table and its
    // shadow tables are part of the 2.5 shape and must stay together.
    for name in [
        "__beaver_log_coverage__",
        "__beaver_sketch_state__",
        "__beaver_sketches_v2__",
        "__beaver_vector_calibration__",
        "__beaver_vector_config__",
        "__beaver_vector_nodes__",
    ] {
        raw.execute_batch(&format!("DROP TABLE IF EXISTS \"{name}\""))
            .unwrap();
    }
    raw.execute_batch(
        "CREATE TABLE IF NOT EXISTS __beaver_manager_versions__(
             namespace TEXT PRIMARY KEY, version INTEGER NOT NULL DEFAULT 0)",
    )
    .unwrap();
    raw.execute("DELETE FROM __beaver_sketches__", []).unwrap();
    for name in ["legacy", "second"] {
        raw.execute(
            "INSERT INTO __beaver_sketches__(name,type,capacity,error_rate,data)
             VALUES (?1,'approx_set',?2,?3,?4)",
            rusqlite::params![name, capacity as i64, error_rate as f64, payload],
        )
        .unwrap();
    }
    raw.execute(
        "INSERT INTO __beaver_sketches__(name,type,capacity,error_rate,data)
         VALUES ('broken','approx_set',?1,?2,?3)",
        rusqlite::params![capacity as i64, error_rate as f64, &payload[..payload.len() - 1]],
    )
    .unwrap();
    drop(raw);
    payload
}

fn matching_options(capacity: u64) -> SketchOptions {
    SketchOptions {
        capacity,
        membership: Some(0.01),
        count: Some(0.01),
        ..Default::default()
    }
    .explicit()
}

#[tokio::test]
async fn a_two_five_archive_reads_its_legacy_sketches_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let text = path.to_string_lossy().into_owned();
    let writer = Database::open(text.clone()).await.unwrap();
    writer
        .dict("legacy")
        .set("k", serde_json::json!(1), None)
        .await
        .unwrap();
    drop(writer);
    let payload = two_five_archive(&path, 1_000, 0.01);
    let before = std::fs::read(&path).unwrap();

    let read = Database::open_read_only(text).await.unwrap();
    let value = read
        .sketch_value("legacy")
        .await
        .unwrap()
        .expect("a legacy row");
    assert!(value.contains(b"member").unwrap());
    assert!(value.count().unwrap() >= 1);
    assert!(read.sketch_value("absent").await.unwrap().is_none());
    let error = read.sketch_value("broken").await.err().unwrap();
    assert!(error.to_string().contains("2.5 sketch payload"), "{error}");

    let matching = read.sketch("legacy", matching_options(1_000)).unwrap();
    assert!(matching.contains(b"member", false).await.unwrap());
    matching.flush().await.unwrap();

    let wrong = read.sketch("second", matching_options(2_000)).unwrap();
    let error = wrong.contains(b"member", false).await.unwrap_err();
    assert!(error.to_string().contains("different options"), "{error}");

    let absent = read.sketch("absent", SketchOptions::default()).unwrap();
    assert_eq!(absent.count().await.unwrap(), 0);
    assert!(!absent.contains(b"other", false).await.unwrap());
    absent.flush().await.unwrap();
    drop(read);

    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(
        payload.len(),
        Shape::legacy(1_000, 0.01).unwrap().payload_bytes()
    );
}

#[tokio::test]
async fn an_encrypted_dictionary_with_metadata_refuses_an_empty_secret() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let db = Database::open(file.path().display().to_string())
        .await
        .unwrap();
    db.encrypted_dict("vault", "right secret".into())
        .await
        .unwrap()
        .set("k", serde_json::json!(1), None)
        .await
        .unwrap();
    let error = db
        .encrypted_dict("vault", String::new())
        .await
        .err()
        .unwrap();
    assert!(matches!(error, Error::CredentialsRequired), "{error}");
}

fn sqlite_failure(
    code: rusqlite::ErrorCode,
    extended_code: i32,
    message: Option<&str>,
) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error {
            code,
            extended_code,
        },
        message.map(str::to_string),
    )
}

#[test]
fn read_only_open_failures_keep_their_typed_shape() {
    use rusqlite::ErrorCode;

    assert!(matches!(
        open_failure(
            sqlite_failure(ErrorCode::DatabaseBusy, 5, Some("busy")),
            false
        ),
        Error::LockTimeout
    ));
    assert!(matches!(
        open_failure(
            sqlite_failure(ErrorCode::DatabaseLocked, 6, Some("locked")),
            false
        ),
        Error::LockTimeout
    ));
    assert!(matches!(
        open_failure(
            sqlite_failure(ErrorCode::ReadOnly, 8, Some("readonly")),
            false
        ),
        Error::ReadOnlyUnavailable(detail) if detail == "readonly"
    ));
    assert!(matches!(
        open_failure(
            sqlite_failure(ErrorCode::ReadOnly, 8, Some("journal")),
            true
        ),
        Error::HotJournal(detail) if detail == "journal"
    ));
    assert!(matches!(
        open_failure(
            sqlite_failure(ErrorCode::CannotOpen, 14, Some("cannot open")),
            false
        ),
        Error::ReadOnlyUnavailable(detail) if detail == "cannot open"
    ));
    assert!(matches!(
        open_failure(
            sqlite_failure(ErrorCode::NotADatabase, 26, Some("not a database")),
            false
        ),
        Error::UnsupportedSchema(detail) if detail == "file is not a SQLite database"
    ));
    assert!(matches!(
        open_failure(
            sqlite_failure(ErrorCode::InternalMalfunction, 2, Some("internal")),
            false
        ),
        Error::Sql(rusqlite::Error::SqliteFailure(_, Some(detail))) if detail == "internal"
    ));
    assert!(matches!(
        open_failure(rusqlite::Error::InvalidQuery, false),
        Error::Sql(rusqlite::Error::InvalidQuery)
    ));
}

#[test]
fn a_read_only_sql_failure_is_typed_the_same_way() {
    use rusqlite::ErrorCode;

    let busy = Error::Sql(sqlite_failure(ErrorCode::DatabaseBusy, 5, None));
    assert!(matches!(read_only_failure(busy, false), Error::LockTimeout));

    let hot = Error::Sql(sqlite_failure(ErrorCode::ReadOnly, 8, Some("hot")));
    assert!(matches!(
        read_only_failure(hot, true),
        Error::HotJournal(detail) if detail == "hot"
    ));
    let cold = Error::Sql(sqlite_failure(ErrorCode::ReadOnly, 8, Some("cold")));
    assert!(matches!(
        read_only_failure(cold, false),
        Error::ReadOnlyUnavailable(detail) if detail == "cold"
    ));

    let open = Error::Sql(sqlite_failure(ErrorCode::CannotOpen, 14, None));
    assert!(matches!(
        read_only_failure(open, false),
        Error::ReadOnlyUnavailable(_)
    ));
    let foreign = Error::Sql(sqlite_failure(ErrorCode::NotADatabase, 26, None));
    assert!(matches!(
        read_only_failure(foreign, false),
        Error::UnsupportedSchema(detail) if detail == "file is not a SQLite database"
    ));
    let other = Error::Sql(sqlite_failure(ErrorCode::InternalMalfunction, 2, None));
    assert!(matches!(read_only_failure(other, false), Error::Sql(_)));
    assert!(matches!(
        read_only_failure(
            Error::Sql(rusqlite::Error::InvalidQuery),
            false
        ),
        Error::Sql(rusqlite::Error::InvalidQuery)
    ));
    assert!(matches!(
        read_only_failure(Error::Invalid("plain".into()), false),
        Error::Invalid(detail) if detail == "plain"
    ));
}

#[test]
fn a_denied_legacy_table_count_is_an_error() {
    let mut connection = Connection::open_in_memory().unwrap();
    connection
        .authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name, .. }
                if table_name == "sqlite_schema" || table_name == "sqlite_master" =>
            {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }))
        .unwrap();
    assert!(super::is_legacy_25(&connection).is_err());
}

#[test]
fn a_denied_upgraded_table_count_is_an_error() {
    let mut connection = Connection::open_in_memory().unwrap();
    for table in LEGACY_25_TABLES {
        connection
            .execute_batch(&format!("CREATE TABLE {table}(x)"))
            .unwrap();
    }
    let selects = Arc::new(AtomicUsize::new(0));
    let seen = selects.clone();
    connection
        .authorizer(Some(move |context: AuthContext<'_>| match context.action {
            // Let the legacy-table count run, then refuse the upgraded-table
            // count that follows it.
            AuthAction::Select => {
                if seen.fetch_add(1, Ordering::Relaxed) == 0 {
                    Authorization::Allow
                } else {
                    Authorization::Deny
                }
            }
            _ => Authorization::Allow,
        }))
        .unwrap();
    assert!(super::is_legacy_25(&connection).is_err());
}

#[test]
fn a_snapshot_that_cannot_be_reopened_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.db");
    assert!(open_snapshot(&missing).is_err());

    drop(Connection::open(&missing).unwrap());
    assert!(open_snapshot(&missing).is_ok());
}
