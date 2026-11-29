use super::Database;
use rusqlite::Connection;

fn path(file: &tempfile::NamedTempFile) -> String {
    file.path().display().to_string()
}

fn journal_mode(path: &str) -> String {
    Connection::open(path)
        .unwrap()
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap()
}

#[tokio::test]
async fn default_connection_commits_at_normal_durability() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let db = Database::open(path(&file)).await.unwrap();
    assert_eq!(db.synchronous().await.unwrap(), 1);
    assert_eq!(journal_mode(&path(&file)), "wal");
}

#[tokio::test]
async fn explicit_normal_matches_the_default() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let db = Database::open_with_synchronous(path(&file), None, false)
        .await
        .unwrap();
    assert_eq!(db.synchronous().await.unwrap(), 1);
    assert_eq!(journal_mode(&path(&file)), "wal");
}

#[tokio::test]
async fn opt_in_connection_commits_at_full_durability() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let db = Database::open_with_synchronous(path(&file), None, true)
        .await
        .unwrap();
    assert_eq!(db.synchronous().await.unwrap(), 2);
    assert_eq!(journal_mode(&path(&file)), "wal");
}

#[tokio::test]
async fn in_memory_database_sets_no_synchronous_pragma() {
    let bare = Connection::open(":memory:").unwrap();
    let default: i64 = bare
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .unwrap();
    for synchronous in [false, true] {
        let db = Database::open_with_synchronous(":memory:".into(), None, synchronous)
            .await
            .unwrap();
        assert_eq!(db.synchronous().await.unwrap(), default);
    }
}

#[test]
fn a_rollback_journal_keeps_the_default_synchronous_level() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let connection = Connection::open(file.path()).unwrap();
    connection
        .pragma_update(None, "journal_mode", "delete")
        .unwrap();
    // A file without WAL keeps SQLite's own default instead of weakening it.
    super::set_synchronous(&connection, false, false).unwrap();
    let level: i64 = connection
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .unwrap();
    assert_eq!(level, 2);
}
