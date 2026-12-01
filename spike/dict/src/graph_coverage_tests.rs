//! Coverage suite for the graph manager and its released schema.
//!
//! Separate from `graph.rs` because the shared-core gate refuses inline
//! `#[cfg(test)]` blocks in the instrumented sources.

use crate::{Database, Error, graph_schema};
use rusqlite::Connection;

#[test]
fn metadata_text_is_raw_and_a_missing_edge_names_the_triple() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let db = Database::open(":memory:".into()).await.unwrap();
        let graph = db.graph("social").unwrap();
        graph
            .link(
                "alice".into(),
                "bob".into(),
                "follows".into(),
                Some(r#"{"since": 2020}"#.into()),
            )
            .await
            .unwrap();
        let edge = graph.get("alice", "bob", "follows").await.unwrap();
        assert_eq!(edge.source, "alice");
        assert_eq!(edge.target, "bob");
        assert_eq!(edge.label, "follows");
        assert_eq!(edge.metadata.as_deref(), Some(r#"{"since": 2020}"#));

        // The core stores text, it does not parse it; the host does.
        graph
            .link(
                "alice".into(),
                "carol".into(),
                "follows".into(),
                Some("not json".into()),
            )
            .await
            .unwrap();
        assert_eq!(
            graph
                .get("alice", "carol", "follows")
                .await
                .unwrap()
                .metadata,
            Some("not json".into())
        );

        let missing = graph.get("nobody", "here", "none").await.unwrap_err();
        assert!(matches!(
            &missing,
            Error::Missing(message)
                if message == "Edge not found: nobody -[none]-> here"
        ));

        graph
            .link("alice".into(), "dave".into(), "follows".into(), None)
            .await
            .unwrap();
        assert_eq!(
            graph
                .get("alice", "dave", "follows")
                .await
                .unwrap()
                .metadata,
            None
        );
    });
}

#[test]
fn linking_the_same_key_replaces_and_labels_stay_separate() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let db = Database::open(":memory:".into()).await.unwrap();
        let graph = db.graph("code").unwrap();
        graph
            .link("a".into(), "b".into(), "calls".into(), Some("1".into()))
            .await
            .unwrap();
        graph
            .link("a".into(), "b".into(), "calls".into(), Some("2".into()))
            .await
            .unwrap();
        graph
            .link("a".into(), "b".into(), "imports".into(), Some("3".into()))
            .await
            .unwrap();
        graph
            .link("a".into(), "c".into(), "calls".into(), None)
            .await
            .unwrap();
        assert_eq!(graph.count().await.unwrap(), 3);
        assert_eq!(
            graph.get("a", "b", "calls").await.unwrap().metadata,
            Some("2".into())
        );
        assert!(graph.linked("a", "b", "calls").await.unwrap());
        assert!(!graph.linked("a", "b", "missing").await.unwrap());

        // Primary-key order: target then label.
        assert_eq!(graph.children("a", None).await.unwrap(), ["b", "b", "c"]);
        assert_eq!(
            graph.children("a", Some("calls")).await.unwrap(),
            ["b", "c"]
        );
        assert_eq!(
            graph.children("a", Some("")).await.unwrap(),
            ["b", "b", "c"]
        );
        assert_eq!(graph.parents("b", None).await.unwrap(), ["a", "a"]);
        assert_eq!(graph.parents("b", Some("imports")).await.unwrap(), ["a"]);
        assert_eq!(graph.parents("b", Some("")).await.unwrap(), ["a", "a"]);
        let edges = graph.edges("a", None).await.unwrap();
        assert_eq!(
            edges
                .iter()
                .map(|edge| (edge.target.as_str(), edge.label.as_str()))
                .collect::<Vec<_>>(),
            [("b", "calls"), ("b", "imports"), ("c", "calls")]
        );
        assert_eq!(graph.edges("a", Some("calls")).await.unwrap().len(), 2);
        assert_eq!(graph.edges("a", Some("")).await.unwrap().len(), 3);

        graph.unlink("a", "b", "calls").await.unwrap();
        assert_eq!(graph.count().await.unwrap(), 2);
        graph.unlink("absent", "edge", "here").await.unwrap();
        assert_eq!(graph.count().await.unwrap(), 2);
        graph.clear().await.unwrap();
        assert_eq!(graph.count().await.unwrap(), 0);
        graph.clear().await.unwrap();
    });
}

#[test]
fn a_transaction_scopes_writes_and_a_rollback_discards_them() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let db = Database::open(":memory:".into()).await.unwrap();
        let graph = db.graph("tx").unwrap();
        graph
            .link("kept".into(), "edge".into(), "one".into(), None)
            .await
            .unwrap();

        let transaction = db.transaction().await.unwrap();
        transaction
            .graph("tx")
            .unwrap()
            .link("discarded".into(), "edge".into(), "one".into(), None)
            .await
            .unwrap();
        assert_eq!(transaction.graph("tx").unwrap().count().await.unwrap(), 2);
        transaction.finish(false).await.unwrap();
        assert_eq!(graph.count().await.unwrap(), 1);
        assert!(!graph.linked("discarded", "edge", "one").await.unwrap());

        let transaction = db.transaction().await.unwrap();
        transaction
            .graph("tx")
            .unwrap()
            .link("kept".into(), "edge".into(), "two".into(), None)
            .await
            .unwrap();
        transaction.finish(true).await.unwrap();
        assert_eq!(graph.count().await.unwrap(), 2);
        assert!(graph.linked("kept", "edge", "two").await.unwrap());
    });
}

#[test]
fn a_name_must_be_nonempty() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let db = Database::open(":memory:".into()).await.unwrap();
        assert!(matches!(db.graph(""), Err(Error::Invalid(_))));
    });
}

#[test]
fn the_released_schema_is_created_and_reread() {
    let connection = Connection::open_in_memory().unwrap();
    assert!(!graph_schema::initialize(&connection, false).unwrap());
    assert!(graph_schema::initialize(&connection, true).unwrap());
    assert!(graph_schema::initialize(&connection, false).unwrap());
    let table: String = connection
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='__beaver_edges__'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(table.contains("PRIMARY KEY (collection, source_item_id, target_item_id, label)"));
    let index: String = connection
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='idx_edges_target'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(index.contains("(collection, target_item_id)"));
}

#[test]
fn a_foreign_table_is_refused_by_name() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE __beaver_edges__(
                collection TEXT NOT NULL,
                source_item_id TEXT NOT NULL,
                target_item_id TEXT NOT NULL,
                label TEXT NOT NULL
            )",
        )
        .unwrap();
    let error = graph_schema::initialize(&connection, true).unwrap_err();
    assert!(
        matches!(&error, Error::UnsupportedSchema(message) if message.contains("unexpected columns")),
        "{error}"
    );
}

#[test]
fn a_view_is_refused() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch("CREATE VIEW __beaver_edges__ AS SELECT 1 AS collection")
        .unwrap();
    assert!(matches!(
        graph_schema::initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn a_wrong_reverse_index_is_refused() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE __beaver_edges__(
                collection TEXT NOT NULL, source_item_id TEXT NOT NULL,
                target_item_id TEXT NOT NULL, label TEXT NOT NULL, metadata TEXT,
                PRIMARY KEY (collection, source_item_id, target_item_id, label)
            );
            CREATE INDEX idx_edges_target ON __beaver_edges__ (target_item_id, collection);",
        )
        .unwrap();
    assert!(matches!(
        graph_schema::initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn a_wrong_primary_key_is_refused() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE __beaver_edges__(
                collection TEXT NOT NULL, source_item_id TEXT NOT NULL,
                target_item_id TEXT NOT NULL, label TEXT NOT NULL, metadata TEXT,
                PRIMARY KEY (collection, source_item_id, label)
            );
            CREATE INDEX idx_edges_target ON __beaver_edges__ (collection, target_item_id);",
        )
        .unwrap();
    assert!(matches!(
        graph_schema::initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn an_extra_trigger_is_refused() {
    let connection = Connection::open_in_memory().unwrap();
    assert!(graph_schema::initialize(&connection, true).unwrap());
    connection
        .execute_batch(
            "CREATE TRIGGER block_edges BEFORE INSERT ON __beaver_edges__
             BEGIN SELECT RAISE(IGNORE); END",
        )
        .unwrap();
    assert!(matches!(
        graph_schema::initialize(&connection, false),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn a_read_only_caller_cannot_add_missing_graph_storage() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let path = file.path().display().to_string();
    {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let db = Database::open(path.clone()).await.unwrap();
            db.graph("keep").unwrap().clear().await.unwrap();
        });
    }
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("DROP INDEX idx_edges_target;")
        .unwrap();
    assert!(!graph_schema::initialize(&connection, false).unwrap());
    assert!(!crate::initialize(&connection, false).unwrap());
    assert!(graph_schema::initialize(&connection, true).unwrap());
    connection
        .execute_batch("DROP TABLE __beaver_edges__;")
        .unwrap();
    assert!(!graph_schema::initialize(&connection, false).unwrap());
}

#[test]
fn an_index_name_on_a_table_is_refused() {
    let connection = Connection::open_in_memory().unwrap();
    assert!(graph_schema::initialize(&connection, true).unwrap());
    connection
        .execute_batch(
            "DROP INDEX idx_edges_target;
             CREATE TABLE idx_edges_target (n);",
        )
        .unwrap();
    assert!(matches!(
        graph_schema::initialize(&connection, false),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn a_nocase_primary_key_is_refused() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE __beaver_edges__(
                collection TEXT NOT NULL, source_item_id TEXT NOT NULL,
                target_item_id TEXT NOT NULL, label TEXT NOT NULL, metadata TEXT,
                PRIMARY KEY (collection COLLATE NOCASE, source_item_id, target_item_id, label)
            );
            CREATE INDEX idx_edges_target ON __beaver_edges__ (collection, target_item_id);",
        )
        .unwrap();
    let error = graph_schema::initialize(&connection, false).unwrap_err();
    assert!(
        matches!(&error, Error::UnsupportedSchema(message) if message.contains("primary key")),
        "{error}"
    );
}

#[test]
fn a_trigger_that_drops_the_row_is_loud() {
    let connection = Connection::open_in_memory().unwrap();
    assert!(graph_schema::initialize(&connection, true).unwrap());
    connection
        .execute_batch(
            "CREATE TRIGGER block_edges BEFORE INSERT ON __beaver_edges__
             BEGIN SELECT RAISE(IGNORE); END",
        )
        .unwrap();
    let error = super::insert(&connection, "loud", "a", "b", "c", None).unwrap_err();
    assert!(matches!(&error, Error::Invalid(message) if message == "edge was not stored"));
}

#[test]
fn a_manager_can_be_reopened_from_a_file() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().display().to_string();
        {
            let db = Database::open(path.clone()).await.unwrap();
            db.graph("persist")
                .unwrap()
                .link("a".into(), "b".into(), "L".into(), Some("{}".into()))
                .await
                .unwrap();
        }
        let db = Database::open(path).await.unwrap();
        let graph = db.graph("persist").unwrap();
        assert_eq!(graph.count().await.unwrap(), 1);
        assert_eq!(graph.children("a", None).await.unwrap(), ["b"]);
    });
}
