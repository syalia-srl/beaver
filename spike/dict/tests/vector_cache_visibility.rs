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
    singleton_replacement().await;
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

async fn singleton_replacement() {
    async fn check(vectors: &beaver_dict::Vectors, expected: &[(&str, [f32; 2])]) {
        for (exact, options) in [(false, Near::k(10)), (true, Near::exact(10))] {
            let search = vectors.near(vec![1.0, 0.0], options).await.unwrap();
            assert_eq!(search.stats.exact, exact || expected.is_empty());
            let hits: Vec<(&str, [f32; 2])> = search
                .hits
                .iter()
                .map(|hit| (hit.id.as_str(), hit.vector.as_slice().try_into().unwrap()))
                .collect();
            assert_eq!(hits.as_slice(), expected);
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir
        .path()
        .join("singleton.db")
        .to_string_lossy()
        .into_owned();
    let db = Database::open(path.clone()).await.unwrap();
    let vectors = db
        .vectors_with(
            "emb",
            VectorOptions {
                exact_bytes: 1,
                ..Default::default()
            },
        )
        .unwrap();
    vectors.set("a", vec![0.0, 1.0]).await.unwrap();
    vectors.create_index().await.unwrap();
    vectors.set("a", vec![1.0, 0.0]).await.unwrap();
    let singleton = [("a", [1.0, 0.0])];
    let pair = [("a", [1.0, 0.0]), ("b", [0.0, 1.0])];
    let inserted = vectors.set("b", vec![0.0, 1.0]).await;
    if inserted.is_err() {
        assert_eq!(vectors.count().await.unwrap(), 1);
        assert!(!vectors.contains("b").await.unwrap());
    }
    inserted.unwrap();
    check(&vectors, &pair).await;

    let tx = db.transaction().await.unwrap();
    let pending = tx.vectors("emb").unwrap();
    pending.delete("b").await.unwrap();
    pending.delete("a").await.unwrap();
    check(&pending, &[]).await;
    pending.set("a", vec![-1.0, 0.0]).await.unwrap();
    check(&pending, &[("a", [-1.0, 0.0])]).await;
    tx.finish(false).await.unwrap();
    check(&vectors, &pair).await;

    let sql = rusqlite::Connection::open(&path).unwrap();
    sql.execute_batch(
        "CREATE TRIGGER reject_node BEFORE INSERT ON __beaver_vector_nodes__
         WHEN new.node=3 BEGIN SELECT RAISE(ABORT, 'node write rejected'); END;",
    )
    .unwrap();
    let error = vectors.set("a", vec![-1.0, 0.0]).await.unwrap_err();
    assert!(error.to_string().contains("node write rejected"), "{error}");
    check(&vectors, &pair).await;
    sql.execute_batch("DROP TRIGGER reject_node").unwrap();
    let rows = sql
        .prepare("SELECT node, item_id, deleted FROM __beaver_vector_nodes__ ORDER BY node")
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        rows,
        [(0, "a".into(), 1), (1, "a".into(), 0), (2, "b".into(), 0)]
    );
    drop(sql);
    drop(vectors);
    drop(db);

    let reopened = Database::open(path).await.unwrap();
    let vectors = reopened.vectors("emb").unwrap();
    check(&vectors, &pair).await;
    vectors.delete("b").await.unwrap();
    check(&vectors, &singleton).await;
    vectors.delete("a").await.unwrap();
    check(&vectors, &[]).await;
    assert_eq!(
        vectors
            .set_many(vec![
                ("a".into(), vec![-1.0, 0.0]),
                ("a".into(), vec![1.0, 0.0])
            ])
            .await
            .unwrap(),
        2
    );
    check(&vectors, &singleton).await;
}

#[tokio::test]
async fn cosine_ranks_by_compatible_score_before_truncating() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scores.db").to_string_lossy().into_owned();
    let db = Database::open(path).await.unwrap();
    let vectors = db
        .vectors_with(
            "scores",
            VectorOptions {
                exact_bytes: 1,
                ..Default::default()
            },
        )
        .unwrap();
    for (id, values) in [("tilted", vec![1.0, 1.0]), ("aligned", vec![2e-5, 0.0])] {
        vectors
            .set_with(id, values, Some(r#"{"tag":"keep"}"#.into()))
            .await
            .unwrap();
    }
    vectors.create_index().await.unwrap();

    for (query, expected) in [(1e-5, ["tilted", "aligned"]), (1.0, ["aligned", "tilted"])] {
        for k in [1, 2] {
            for exact in [false, true] {
                for restricted in [false, true] {
                    let mut options = if exact { Near::exact(k) } else { Near::k(k) };
                    if restricted {
                        options.candidate_ids = Some(vec!["tilted".into(), "aligned".into()]);
                        options.filters = vec![Filter {
                            path: "tag".into(),
                            operator: Operator::Eq,
                            value: serde_json::json!("keep"),
                        }];
                    }
                    let search = vectors.near(vec![query, 0.0], options).await.unwrap();
                    assert_eq!(search.stats.exact, exact || restricted);
                    let ids: Vec<_> = search.hits.iter().map(|hit| hit.id.as_str()).collect();
                    assert_eq!(ids, expected[..k]);
                    for hit in search.hits {
                        let (distance, expected_score) = if hit.id == "aligned" {
                            (0.0, (1.0 - (query * 2e-5) / (query * 2e-5 + 1e-10)) / 2.0)
                        } else {
                            (0.29289323, 0.14645)
                        };
                        assert!((hit.distance - distance).abs() < 1e-6);
                        assert!((hit.score - expected_score).abs() < 5e-6);
                    }
                }
            }
        }
    }

    assert!(matches!(
        vectors.set("zero", vec![0.0; 2]).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        vectors.near(vec![0.0; 2], Near::exact(1)).await,
        Err(Error::Invalid(_))
    ));

    for id in ["z-tie", "a-tie"] {
        vectors.set(id, vec![1.0, 0.0]).await.unwrap();
    }
    for options in [Near::exact(1), Near::k(1)] {
        let found = vectors.near(vec![1e-5, 0.0], options).await.unwrap();
        assert_eq!(found.hits[0].id, "a-tie");
    }
}

#[tokio::test]
async fn calibration_matches_public_results_at_every_width() {
    for tiny_count in [80, 12] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calibration.db");
        let db = Database::open(path.to_str().unwrap().to_owned())
            .await
            .unwrap();
        let vectors = db
            .vectors_with(
                "emb",
                VectorOptions {
                    exact_bytes: 1,
                    ..Default::default()
                },
            )
            .unwrap();
        let tiny = vec![1.1e-5, 0.0];
        let mut rows: Vec<_> = (0..tiny_count)
            .map(|i| (format!("a{i:02}"), tiny.clone()))
            .collect();
        rows.push(("z".into(), vec![1.0, 1.0]));
        for (id, values) in &rows {
            vectors.set(id, values.clone()).await.unwrap();
        }
        vectors.create_index().await.unwrap();

        let curve = vectors.calibrate(1, 4).await.unwrap();
        let raw = rusqlite::Connection::open(path).unwrap();
        assert_eq!(curve.points.len(), 13);
        for point in &curve.points {
            raw.execute(
                "UPDATE __beaver_vector_calibration__ SET recall=(ef=?), recall_sd=0",
                [point.ef as i64],
            )
            .unwrap();
            let mut hits = 0;
            for sample in 0..4 {
                let query = &rows[sample * rows.len() / 4].1;
                let exact = vectors.near(query.clone(), Near::exact(1)).await.unwrap();
                assert_eq!(exact.hits[0].id, "z");
                let approximate = vectors
                    .near(query.clone(), Near::recall(1, 0.95))
                    .await
                    .unwrap();
                assert!(!approximate.stats.exact);
                assert_eq!(approximate.stats.ef as usize, point.ef);
                hits += usize::from(exact.hits[0].id == approximate.hits[0].id);
            }
            let mean = hits as f32 / 4.0;
            assert_eq!(point.samples, 4);
            assert_eq!(
                point.recall, mean,
                "tiny_count={tiny_count}, ef={}",
                point.ef
            );
            assert_eq!(point.sd, (mean * (1.0 - mean)).sqrt());
        }
    }
}
