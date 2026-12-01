use beaver_dict::{Database, Error};
use rusqlite::{types::ValueRef, Connection};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use tempfile::tempdir;

async fn open(path: &Path) -> Database {
    Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap()
}

fn unrelated(path: &Path) -> Vec<(String, Vec<Vec<String>>)> {
    let connection = Connection::open(path).unwrap();
    connection.busy_timeout(Duration::from_secs(10)).unwrap();
    let mut tables = Vec::new();
    for table in ["__beaver_dicts__", "__beaver_lists__", "__beaver_logs__"] {
        let mut statement = connection
            .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
            .unwrap();
        let columns = statement.column_count();
        let rows = statement
            .query_map([], |row| {
                let mut fields = Vec::with_capacity(columns);
                for index in 0..columns {
                    fields.push(match row.get_ref(index)? {
                        ValueRef::Null => "null".into(),
                        ValueRef::Integer(value) => value.to_string(),
                        ValueRef::Real(value) => format!("{value:?}"),
                        ValueRef::Text(value) => format!("{:?}", String::from_utf8_lossy(value)),
                        ValueRef::Blob(value) => format!("{value:?}"),
                    });
                }
                Ok(fields)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        tables.push((table.to_owned(), rows));
    }
    tables
}

#[tokio::test]
async fn link_traverse_and_clear_on_a_file() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("graph.db");
    {
        let db = open(&path).await;
        let graph = db.graph("social").unwrap();
        graph
            .link(
                "alice".into(),
                "bob".into(),
                "follows".into(),
                Some(r#"{"since":2020}"#.into()),
            )
            .await
            .unwrap();
        graph
            .link("alice".into(), "bob".into(), "blocks".into(), None)
            .await
            .unwrap();
        graph
            .link("alice".into(), "carol".into(), "follows".into(), None)
            .await
            .unwrap();
        assert_eq!(graph.count().await.unwrap(), 3);
        assert_eq!(
            graph.children("alice", None).await.unwrap(),
            ["bob", "bob", "carol"]
        );
        assert_eq!(
            graph.parents("bob", None).await.unwrap(),
            ["alice", "alice"]
        );
        assert_eq!(
            graph.edges("alice", Some("follows")).await.unwrap().len(),
            2
        );
        let edge = graph.get("alice", "bob", "follows").await.unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(edge.metadata.as_deref().unwrap()).unwrap(),
            json!({"since": 2020})
        );
        assert!(graph.linked("alice", "bob", "blocks").await.unwrap());
        assert!(!graph.linked("alice", "dave", "follows").await.unwrap());
        assert!(matches!(
            graph.get("alice", "dave", "follows").await,
            Err(Error::Missing(_))
        ));
    }
    {
        let db = open(&path).await;
        let graph = db.graph("social").unwrap();
        assert_eq!(graph.count().await.unwrap(), 3);
        graph.clear().await.unwrap();
        assert_eq!(graph.count().await.unwrap(), 0);
    }
}

#[tokio::test]
async fn a_transaction_commits_and_rolls_back_graph_writes() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let graph = db.graph("tx").unwrap();
    graph
        .link("a".into(), "b".into(), "L".into(), None)
        .await
        .unwrap();

    let transaction = db.transaction().await.unwrap();
    transaction
        .graph("tx")
        .unwrap()
        .link("discarded".into(), "b".into(), "L".into(), None)
        .await
        .unwrap();
    transaction.finish(false).await.unwrap();
    assert_eq!(graph.count().await.unwrap(), 1);

    let transaction = db.transaction().await.unwrap();
    transaction
        .graph("tx")
        .unwrap()
        .link("kept".into(), "b".into(), "L".into(), None)
        .await
        .unwrap();
    transaction.finish(true).await.unwrap();
    assert_eq!(graph.count().await.unwrap(), 2);
}

fn run_reference(python: &PathBuf, path: &Path, phase: &str) {
    let output = Command::new(python)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/graph_exchange_25.py"
        ))
        .arg(phase)
        .arg(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "2.5 {} failed:\n{}\n{}",
        phase,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
#[ignore = "requires REFERENCE_PYTHON with beaver-db==2.5.0"]
async fn installed_25_graph_exchange_both_directions() {
    let python = std::env::var_os("REFERENCE_PYTHON").expect("set REFERENCE_PYTHON");
    let python = PathBuf::from(python);
    let directory = tempdir().unwrap();
    let path = directory.path().join("exchange.db");

    run_reference(&python, &path, "write");
    let before = unrelated(&path);
    assert_eq!(before.iter().map(|(_, rows)| rows.len()).sum::<usize>(), 4);

    {
        let db = open(&path).await;
        let graph = db.graph("shared").unwrap();
        assert_eq!(graph.count().await.unwrap(), 8);
        assert_eq!(
            graph.children("alice", None).await.unwrap(),
            ["bob", "bob", "carol", "carol"]
        );
        assert_eq!(graph.parents("alice", None).await.unwrap(), ["dave"]);
        assert_eq!(graph.parents("order", None).await.unwrap(), ["a", "m", "z"]);
        assert_eq!(
            graph
                .edges("alice", None)
                .await
                .unwrap()
                .iter()
                .map(|edge| (edge.target.as_str(), edge.label.as_str()))
                .collect::<Vec<_>>(),
            [
                ("bob", "blocks"),
                ("bob", "follows"),
                ("carol", "follows"),
                ("carol", "works_with"),
            ]
        );
        let follows = graph.get("alice", "bob", "follows").await.unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(follows.metadata.as_deref().unwrap())
                .unwrap(),
            json!({"since": 2020, "note": "café"})
        );
        assert_eq!(
            graph
                .get("alice", "carol", "works_with")
                .await
                .unwrap()
                .metadata,
            None
        );

        graph
            .link(
                "rust".into(),
                "alice".into(),
                "linked".into(),
                Some(r#"{"from":"rust"}"#.into()),
            )
            .await
            .unwrap();
        graph
            .link(
                "alice".into(),
                "bob".into(),
                "follows".into(),
                Some(r#"{"since":2022}"#.into()),
            )
            .await
            .unwrap();
        graph.unlink("alice", "carol", "works_with").await.unwrap();
        assert_eq!(graph.count().await.unwrap(), 8);
    }
    assert_eq!(unrelated(&path), before, "Rust changed an unrelated table");

    // The released package reads the Rust edges and adds one of its own.
    run_reference(&python, &path, "verify");
    assert_eq!(unrelated(&path), before, "2.5 changed an unrelated table");

    {
        let db = open(&path).await;
        let graph = db.graph("shared").unwrap();
        assert_eq!(graph.count().await.unwrap(), 9);
        assert!(graph.linked("final", "alice", "closes").await.unwrap());
        assert_eq!(
            graph.get("alice", "bob", "follows").await.unwrap().metadata,
            Some(r#"{"since":2022}"#.into())
        );
        assert_eq!(
            graph.children("alice", Some("follows")).await.unwrap(),
            ["bob", "carol"]
        );
        assert_eq!(
            graph.parents("alice", None).await.unwrap(),
            ["dave", "final", "rust"]
        );
    }

    let connection = Connection::open(&path).unwrap();
    assert_eq!(
        connection
            .query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert_eq!(unrelated(&path), before);
}
