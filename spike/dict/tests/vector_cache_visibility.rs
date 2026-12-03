use beaver_dict::{Database, Error, Filter, Near, Operator, VectorOptions};

async fn visibility(graph: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vectors.db").to_string_lossy().into_owned();
    let writer = Database::open(path.clone()).await.unwrap();
    let reader = Database::open(path.clone()).await.unwrap();
    let options = VectorOptions {
        exact_bytes: if graph { 1 } else { 4 * 1024 * 1024 },
        ..Default::default()
    };
    let vectors = writer.vectors_with("vectors", options).unwrap();
    let other = reader.vectors("vectors").unwrap();
    vectors
        .set_with("kept", vec![0.0, 1.0], Some(r#"{"tag":"blue"}"#.into()))
        .await
        .unwrap();
    if graph {
        vectors.create_index().await.unwrap();
        assert_eq!(vectors.set_many(Vec::new()).await.unwrap(), 0);
    }

    async fn ids(vectors: &beaver_dict::Vectors, graph: bool) -> Vec<String> {
        let search = vectors.near(vec![1.0, 0.0], Near::k(10)).await.unwrap();
        assert_eq!(search.stats.exact, !graph);
        search.hits.into_iter().map(|hit| hit.id).collect()
    }

    assert_eq!(ids(&vectors, graph).await, ["kept"]);
    for commit in [false, true] {
        assert_eq!(ids(&other, graph).await, ["kept"]);
        let tx = writer.transaction().await.unwrap();
        let pending = tx.vectors("vectors").unwrap();
        pending.set("pending", vec![1.0, 0.0]).await.unwrap();
        assert_eq!(ids(&pending, graph).await, ["pending", "kept"]);
        tx.finish(commit).await.unwrap();
        if commit {
            assert_eq!(ids(&vectors, graph).await, ["pending", "kept"]);
            assert_eq!(ids(&other, graph).await, ["pending", "kept"]);
        } else {
            assert!(matches!(
                vectors.get("pending").await,
                Err(Error::Missing(_))
            ));
            assert_eq!(vectors.stats().await.unwrap().count, 1);
            assert_eq!(ids(&vectors, graph).await, ["kept"]);
            assert_eq!(ids(&other, graph).await, ["kept"]);
        }
    }

    let tx = writer.transaction().await.unwrap();
    let pending = tx.vectors("vectors").unwrap();
    pending.delete("kept").await.unwrap();
    assert_eq!(ids(&pending, graph).await, ["pending"]);
    tx.finish(false).await.unwrap();
    assert_eq!(ids(&vectors, graph).await, ["pending", "kept"]);

    let mut both = Near::filtered(
        1,
        vec![Filter {
            path: "tag".into(),
            operator: Operator::Eq,
            value: serde_json::json!("blue"),
        }],
    );
    both.candidate_ids = Some(vec![
        "pending".into(),
        "missing".into(),
        "kept".into(),
        "kept".into(),
    ]);
    let filtered = vectors.near(vec![1.0, 0.0], both.clone()).await.unwrap();
    let hit = &filtered.hits[0];
    assert_eq!(filtered.hits.len(), 1);
    assert_eq!(hit.id, "kept");
    assert_eq!(hit.vector, [0.0, 1.0]);
    assert_eq!(hit.metadata.as_deref(), Some(r#"{"tag":"blue"}"#));
    assert_eq!((hit.score, hit.distance), (0.5, 1.0));
    let item = vectors.fetch("kept").await.unwrap();
    assert_eq!(item.vector, hit.vector);
    assert_eq!(item.metadata, hit.metadata);
    assert_eq!(item.score, 0.0);
    both.candidate_ids = Some(vec![]);
    assert!(
        vectors
            .near(vec![1.0, 0.0], both)
            .await
            .unwrap()
            .hits
            .is_empty()
    );

    let reopened = Database::open(path)
        .await
        .unwrap()
        .vectors("vectors")
        .unwrap();
    assert_eq!(ids(&reopened, graph).await, ["pending", "kept"]);
    other.delete("pending").await.unwrap();
    assert_eq!(ids(&vectors, graph).await, ["kept"]);
    assert_eq!(ids(&reopened, graph).await, ["kept"]);
}

#[tokio::test]
async fn exact_cache_visibility() {
    visibility(false).await;
}

#[tokio::test]
async fn graph_cache_visibility() {
    visibility(true).await;
}

#[tokio::test]
async fn exact_cache_reopen_and_read_snapshot() {
    async fn ids(vectors: &beaver_dict::Vectors) -> Vec<String> {
        vectors
            .near(vec![1.0, 0.0], Near::exact(10))
            .await
            .unwrap()
            .hits
            .into_iter()
            .map(|hit| hit.id)
            .collect()
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vectors.db").to_string_lossy().into_owned();
    {
        let db = Database::open(path.clone()).await.unwrap();
        let vectors = db.vectors("vectors").unwrap();
        vectors.set("a", vec![1.0, 0.0]).await.unwrap();
        assert_eq!(ids(&vectors).await, ["a"]);
        let sibling = db.clone().vectors("vectors").unwrap();
        assert!(sibling.stats().await.unwrap().arena_bytes > 0);
    }
    {
        // An external writer updates the shared 2.5/3.0 value table.
        let external = rusqlite::Connection::open(&path).unwrap();
        external
            .execute(
                "INSERT INTO __beaver_vectors__ (collection, item_id, vector, metadata)
                 SELECT collection, 'b', vector, metadata FROM __beaver_vectors__
                 WHERE collection = 'vectors' AND item_id = 'a'",
                [],
            )
            .unwrap();
    }
    let reader = Database::open(path.clone()).await.unwrap();
    let vectors = reader.vectors("vectors").unwrap();
    assert_eq!(ids(&vectors).await, ["a", "b"]);

    let snapshot = reader.session(Some(false)).await.unwrap();
    let pinned = snapshot.vectors("vectors").unwrap();
    assert_eq!(ids(&pinned).await, ["a", "b"]);
    let writer = Database::open(path).await.unwrap();
    let writes = writer.vectors("vectors").unwrap();
    writes.set("c", vec![0.0, 1.0]).await.unwrap();
    assert_eq!(ids(&pinned).await, ["a", "b"]);
    snapshot.finish(false).await.unwrap();
    assert_eq!(ids(&vectors).await, ["a", "b", "c"]);

    assert!(matches!(
        writes
            .set_many(vec![
                ("discarded".into(), vec![1.0, 0.0]),
                ("bad-dimension".into(), vec![1.0]),
            ])
            .await,
        Err(Error::Invalid(_))
    ));
    assert_eq!(ids(&writes).await, ["a", "b", "c"]);
    assert_eq!(ids(&vectors).await, ["a", "b", "c"]);
}
