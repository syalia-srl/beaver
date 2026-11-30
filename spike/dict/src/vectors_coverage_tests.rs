//! Slice tests for vector collections: the value table, the dimension and
//! metric rules, and the exact tier over the float32 arena.

use crate::vectors::MAX_DIMENSION;
use crate::{Database, Error, Metric, Near, VectorOptions};
use rusqlite::Connection;

async fn database() -> Database {
    Database::open(":memory:".into()).await.unwrap()
}

fn file(dir: &tempfile::TempDir) -> String {
    dir.path().join("vectors.db").to_str().unwrap().to_owned()
}

#[tokio::test]
async fn set_get_roundtrip_keeps_bytes_and_metadata() {
    let db = database().await;
    let v = db.vectors("emb").unwrap();
    v.set_with("a", vec![0.1, 0.2, 0.3], Some(r#"{"kind":"a"}"#.to_owned()))
        .await
        .unwrap();
    v.set("b", vec![1.0, 0.0, 0.0]).await.unwrap();
    assert_eq!(v.get("a").await.unwrap(), vec![0.1, 0.2, 0.3]);
    let item = v.fetch("a").await.unwrap();
    assert_eq!(item.id, "a");
    assert_eq!(item.metadata.as_deref(), Some(r#"{"kind":"a"}"#));
    assert!(v.contains("a").await.unwrap());
    assert!(!v.contains("gone").await.unwrap());
    assert_eq!(v.count().await.unwrap(), 2);
    assert!(matches!(v.get("gone").await, Err(Error::Missing(_))));
}

#[tokio::test]
async fn bytes_set_matches_float_set() {
    let db = database().await;
    let v = db.vectors("emb").unwrap();
    let mut bytes = Vec::new();
    for value in [0.5f32, -1.5, 2.25] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    v.set_bytes("x", bytes, None).await.unwrap();
    assert_eq!(v.get("x").await.unwrap(), vec![0.5, -1.5, 2.25]);
    assert!(matches!(
        v.set_bytes("y", vec![1, 2, 3], None).await,
        Err(Error::Invalid(_))
    ));
}

#[tokio::test]
async fn dimension_is_fixed_by_the_first_write() {
    let db = database().await;
    let v = db.vectors("emb").unwrap();
    v.set("a", vec![1.0, 2.0]).await.unwrap();
    let error = v.set("b", vec![1.0, 2.0, 3.0]).await.unwrap_err();
    assert!(format!("{error}").contains("holds 2 dimensions, got 3"));
    assert_eq!(v.config().await.unwrap().dim, 2);
}

#[tokio::test]
async fn opened_dimension_is_enforced() {
    let db = database().await;
    let error = db
        .vectors_with(
            "emb",
            VectorOptions {
                dim: Some(4),
                ..Default::default()
            },
        )
        .unwrap()
        .set("a", vec![1.0, 2.0])
        .await
        .unwrap_err();
    assert!(format!("{error}").contains("opened with 4 dimensions"));
}

#[tokio::test]
async fn rejects_vectors_that_cannot_be_ranked() {
    let db = database().await;
    let cosine = db.vectors("emb").unwrap();
    assert!(matches!(
        cosine.set("zero", vec![0.0, 0.0]).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        cosine.set("nan", vec![1.0, f32::NAN]).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        cosine.set("inf", vec![f32::INFINITY, 1.0]).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        cosine.set("empty", Vec::new()).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        cosine.near(vec![1.0], Near::k(1)).await,
        Err(Error::Missing(_))
    ));
    cosine.set("ok", vec![1.0, 1.0]).await.unwrap();
    assert!(matches!(
        cosine.near(vec![0.0, 0.0], Near::k(1)).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        cosine.near(vec![1.0, 1.0, 1.0], Near::k(1)).await,
        Err(Error::Invalid(_))
    ));
    // A zero vector is fine for euclidean: it is a point, not a direction.
    let map = db
        .vectors_with(
            "map",
            VectorOptions {
                metric: Metric::Euclid,
                ..Default::default()
            },
        )
        .unwrap();
    map.set("origin", vec![0.0, 0.0]).await.unwrap();
    assert_eq!(map.count().await.unwrap(), 1);
}

#[tokio::test]
async fn euclidean_scan_returns_true_neighbours() {
    let db = database().await;
    let map = db
        .vectors_with(
            "map",
            VectorOptions {
                metric: Metric::Euclid,
                dim: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
    for (id, x, y) in [("a", 0.0, 0.0), ("b", 3.0, 4.0), ("c", 1.0, 0.0)] {
        map.set(id, vec![x, y]).await.unwrap();
    }
    let found = map.near(vec![0.9, 0.1], Near::k(2)).await.unwrap();
    assert!(found.stats.exact);
    assert_eq!(found.stats.visited, 3);
    let ids: Vec<&str> = found.hits.iter().map(|hit| hit.id.as_str()).collect();
    assert_eq!(ids, vec!["c", "a"]);
    assert!((found.hits[0].distance - 0.1f32.hypot(0.1)).abs() < 1e-6);
    assert!((found.hits[1].distance - 0.9f32.hypot(0.1)).abs() < 1e-6);
}

#[tokio::test]
async fn cosine_and_inner_product_rank_as_documented() {
    let db = database().await;
    let cosine = db.vectors("cos").unwrap();
    cosine.set("same", vec![2.0, 0.0]).await.unwrap();
    cosine.set("orthogonal", vec![0.0, 3.0]).await.unwrap();
    cosine.set("opposite", vec![-5.0, 0.0]).await.unwrap();
    let found = cosine.near(vec![1.0, 0.0], Near::k(3)).await.unwrap();
    let ids: Vec<&str> = found.hits.iter().map(|hit| hit.id.as_str()).collect();
    assert_eq!(ids, vec!["same", "orthogonal", "opposite"]);
    assert!(found.hits[0].distance.abs() < 1e-6);
    assert!((found.hits[1].distance - 1.0).abs() < 1e-6);
    assert!((found.hits[2].distance - 2.0).abs() < 1e-6);
    // The stored vector keeps the magnitude the caller wrote.
    assert_eq!(cosine.get("same").await.unwrap(), vec![2.0, 0.0]);

    let ip = db
        .vectors_with(
            "ip",
            VectorOptions {
                metric: Metric::InnerProduct,
                ..Default::default()
            },
        )
        .unwrap();
    ip.set("big", vec![3.0, 0.0]).await.unwrap();
    ip.set("small", vec![1.0, 0.0]).await.unwrap();
    ip.set("negative", vec![-2.0, 0.0]).await.unwrap();
    let found = ip.near(vec![1.0, 0.0], Near::k(3)).await.unwrap();
    let ids: Vec<&str> = found.hits.iter().map(|hit| hit.id.as_str()).collect();
    assert_eq!(ids, vec!["big", "small", "negative"]);
    assert_eq!(found.hits[0].distance, -3.0);
}

#[tokio::test]
async fn k_is_clamped_and_ties_break_by_id() {
    let db = database().await;
    let v = db
        .vectors_with(
            "map",
            VectorOptions {
                metric: Metric::Euclid,
                ..Default::default()
            },
        )
        .unwrap();
    v.set("b", vec![1.0, 0.0]).await.unwrap();
    v.set("a", vec![1.0, 0.0]).await.unwrap();
    v.set("c", vec![0.0, 2.0]).await.unwrap();
    assert_eq!(
        v.near(vec![0.0, 0.0], Near::k(0)).await.unwrap().hits.len(),
        0
    );
    let all = v.near(vec![0.0, 0.0], Near::k(99)).await.unwrap();
    assert_eq!(all.hits.len(), 3);
    assert_eq!(all.hits[0].id, "a");
    assert_eq!(all.hits[1].id, "b");
}

#[tokio::test]
async fn near_reports_its_cost_and_metadata() {
    let db = database().await;
    let v = db.vectors("emb").unwrap();
    v.set_with("a", vec![1.0, 0.0], Some(r#"{"tag":"x"}"#.to_owned()))
        .await
        .unwrap();
    let found = v.near(vec![1.0, 0.0], Near::k(1)).await.unwrap();
    assert_eq!(found.hits[0].metadata.as_deref(), Some(r#"{"tag":"x"}"#));
    assert!(found.stats.millis >= 0.0);
    assert_eq!(found.stats.ef, 0);
    assert!(!found.stats.saturated);
}

#[tokio::test]
async fn delete_count_and_clear() {
    let db = database().await;
    let v = db.vectors("emb").unwrap();
    v.set("a", vec![1.0, 0.0]).await.unwrap();
    v.set("b", vec![0.0, 1.0]).await.unwrap();
    v.delete("a").await.unwrap();
    assert!(matches!(v.delete("a").await, Err(Error::Missing(_))));
    assert_eq!(v.count().await.unwrap(), 1);
    v.clear().await.unwrap();
    assert_eq!(v.count().await.unwrap(), 0);
    let empty = v.near(vec![1.0, 0.0], Near::k(5)).await.unwrap();
    assert!(empty.hits.is_empty());
}

#[tokio::test]
async fn above_the_budget_asks_for_an_index() {
    let db = database().await;
    let v = db
        .vectors_with(
            "emb",
            VectorOptions {
                exact_bytes: 8,
                ..Default::default()
            },
        )
        .unwrap();
    v.set("a", vec![1.0, 0.0]).await.unwrap();
    v.set("b", vec![0.0, 1.0]).await.unwrap();
    v.set("c", vec![0.5, 0.5]).await.unwrap();
    let error = v.near(vec![1.0, 0.0], Near::k(1)).await.unwrap_err();
    assert!(format!("{error}").contains("call create_index()"));
    assert!(v.stats().await.unwrap().tier == "graph");
    // The explicit override still works and is exact.
    let forced = v.near(vec![1.0, 0.0], Near::exact(1)).await.unwrap();
    assert!(forced.stats.exact);
    assert_eq!(forced.hits.len(), 1);
}

#[tokio::test]
async fn stats_reports_the_scan_tier_and_an_empty_collection() {
    let db = database().await;
    let empty = db.vectors("emb").unwrap().stats().await.unwrap();
    assert_eq!(empty.count, 0);
    assert_eq!(empty.dim, 0);
    assert_eq!(empty.tier, "scan");
    let v = db.vectors("emb").unwrap();
    v.set("a", vec![1.0, 0.0]).await.unwrap();
    let stats = v.stats().await.unwrap();
    assert_eq!(stats.dim, 2);
    assert_eq!(stats.metric, "cosine");
    assert_eq!(stats.count, 1);
    assert_eq!(stats.tier, "scan");
    assert_eq!(stats.legacy_lsh, false);
    assert_eq!(stats.indexed, 0);
}

#[tokio::test]
async fn a_file_backed_collection_reuses_its_arena_and_drops_it_on_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir);
    let db = Database::open(path.clone()).await.unwrap();
    let v = db.vectors("emb").unwrap();
    v.set("a", vec![1.0, 0.0]).await.unwrap();
    v.set("b", vec![0.0, 1.0]).await.unwrap();
    let first = v.near(vec![1.0, 0.0], Near::k(1)).await.unwrap();
    assert_eq!(first.hits[0].id, "a");
    assert!(v.stats().await.unwrap().arena_bytes > 0);
    v.set("c", vec![0.9, 0.1]).await.unwrap();
    assert_eq!(v.stats().await.unwrap().arena_bytes, 0);
    let second = v.near(vec![0.9, 0.1], Near::k(1)).await.unwrap();
    assert_eq!(second.hits[0].id, "c");
    assert!(second.stats.exact);
}

#[tokio::test]
async fn a_second_connection_sees_writes_through_the_data_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir);
    let writer = Database::open(path.clone()).await.unwrap();
    let reader = Database::open(path).await.unwrap();
    writer
        .vectors("emb")
        .unwrap()
        .set("a", vec![1.0, 0.0])
        .await
        .unwrap();
    let first = reader
        .vectors("emb")
        .unwrap()
        .near(vec![1.0, 0.0], Near::k(1))
        .await
        .unwrap();
    assert_eq!(first.hits.len(), 1);
    writer
        .vectors("emb")
        .unwrap()
        .set("b", vec![0.0, 1.0])
        .await
        .unwrap();
    let second = reader
        .vectors("emb")
        .unwrap()
        .near(vec![1.0, 0.0], Near::k(2))
        .await
        .unwrap();
    assert_eq!(second.hits.len(), 2);
}

#[tokio::test]
async fn a_legacy_2_5_file_opens_and_reports_its_lsh_tables() {
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir);
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE __beaver_vectors__(
                 collection TEXT NOT NULL, item_id TEXT NOT NULL,
                 vector BLOB NOT NULL, metadata TEXT,
                 PRIMARY KEY (collection, item_id));
             CREATE TABLE __beaver_lsh_config__(
                 collection TEXT PRIMARY KEY, hyperplanes BLOB NOT NULL);
             CREATE TABLE __beaver_lsh_index__(
                 collection TEXT NOT NULL, bucket_id INTEGER NOT NULL,
                 item_id TEXT NOT NULL,
                 PRIMARY KEY (collection, bucket_id, item_id));",
        )
        .unwrap();
        let mut bytes = Vec::new();
        for value in [1.0f32, 0.0, 0.0] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        c.execute(
            "INSERT INTO __beaver_vectors__ (collection, item_id, vector, metadata)
             VALUES ('emb', 'old', ?1, '{\"from\":\"2.5\"}')",
            [bytes],
        )
        .unwrap();
    }
    let db = Database::open(path).await.unwrap();
    let v = db.vectors("emb").unwrap();
    assert_eq!(v.get("old").await.unwrap(), vec![1.0, 0.0, 0.0]);
    let stats = v.stats().await.unwrap();
    assert!(stats.legacy_lsh);
    let found = v.near(vec![1.0, 0.0, 0.0], Near::k(1)).await.unwrap();
    assert_eq!(found.hits[0].id, "old");
}

#[tokio::test]
async fn a_foreign_table_shape_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir);
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch("CREATE TABLE __beaver_vectors__(collection TEXT)")
            .unwrap();
    }
    let error = match Database::open(path).await {
        Ok(_) => panic!("a foreign vector table must be refused"),
        Err(error) => error,
    };
    assert!(matches!(error, Error::UnsupportedSchema(_)));
}

#[tokio::test]
async fn names_must_be_nonempty() {
    let db = database().await;
    assert!(matches!(db.vectors(""), Err(Error::Invalid(_))));
    assert!(matches!(
        db.vectors_with(
            "x",
            VectorOptions {
                dim: Some(0),
                ..Default::default()
            }
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        db.vectors_with(
            "x",
            VectorOptions {
                dim: Some(MAX_DIMENSION + 1),
                ..Default::default()
            }
        ),
        Err(Error::Invalid(_))
    ));
}

// --- the graph tier ---------------------------------------------------------

use crate::vector_graph::SplitMix64;

fn random_vectors(count: usize, dim: usize, seed: u64) -> Vec<(String, Vec<f32>)> {
    let mut rng = SplitMix64::new(seed);
    (0..count)
        .map(|index| {
            let vector = (0..dim)
                .map(|_| (rng.next_f64() * 2.0 - 1.0) as f32)
                .collect::<Vec<f32>>();
            (format!("v{index:05}"), vector)
        })
        .collect()
}

async fn indexed(count: usize, dim: usize) -> (Database, crate::Vectors) {
    let db = database().await;
    let v = db
        .vectors_with(
            "emb",
            VectorOptions {
                dim: Some(dim),
                exact_bytes: 8,
                ..Default::default()
            },
        )
        .unwrap();
    for (id, vector) in random_vectors(count, dim, 11) {
        v.set(&id, vector).await.unwrap();
    }
    v.create_index().await.unwrap();
    let _ = count;
    (db, v)
}

#[tokio::test]
async fn the_graph_answers_with_exact_distances() {
    let (_db, v) = indexed(300, 8).await;
    let query = vec![0.1f32, -0.2, 0.3, 0.4, -0.5, 0.6, 0.7, -0.8];
    let found = v.near(query.clone(), Near::k(5)).await.unwrap();
    assert!(!found.stats.exact);
    assert!(found.stats.ef >= 64);
    assert!(found.stats.visited > 0);
    assert_eq!(found.hits.len(), 5);
    // Every returned distance is the true one, not the int8 approximation.
    for hit in &found.hits {
        let stored = v.get(&hit.id).await.unwrap();
        let expected = 1.0
            - stored.iter().zip(&query).map(|(a, b)| a * b).sum::<f32>()
                / (stored.iter().map(|x| x * x).sum::<f32>().sqrt()
                    * query.iter().map(|x| x * x).sum::<f32>().sqrt());
        assert!((hit.distance - expected).abs() < 1e-4, "{}", hit.id);
    }
}

#[tokio::test]
async fn recall_meets_the_default_width() {
    let (_db, v) = indexed(2000, 16).await;
    let mut rng = SplitMix64::new(99);
    let mut hits = 0usize;
    let mut total = 0usize;
    for _ in 0..40 {
        let query: Vec<f32> = (0..16)
            .map(|_| (rng.next_f64() * 2.0 - 1.0) as f32)
            .collect();
        let exact: Vec<String> = v
            .near(query.clone(), Near::exact(10))
            .await
            .unwrap()
            .hits
            .into_iter()
            .map(|hit| hit.id)
            .collect();
        let found: Vec<String> = v
            .near(query, Near::k(10))
            .await
            .unwrap()
            .hits
            .into_iter()
            .map(|hit| hit.id)
            .collect();
        assert_eq!(exact.len(), 10);
        hits += found.iter().filter(|id| exact.contains(id)).count();
        total += exact.len();
    }
    let recall = hits as f32 / total as f32;
    assert!(recall >= 0.9, "recall {recall}");
}

#[tokio::test]
async fn a_vector_written_after_the_index_is_searchable() {
    let (_db, v) = indexed(200, 6).await;
    let fresh = vec![1.0f32, 0.0, 0.0, 0.0, 0.0, 0.0];
    v.set("fresh", fresh.clone()).await.unwrap();
    let found = v.near(fresh, Near::k(1)).await.unwrap();
    assert_eq!(found.hits[0].id, "fresh");
    assert_eq!(v.count().await.unwrap(), 201);
}

#[tokio::test]
async fn replacing_a_vector_retires_the_old_node() {
    let (_db, v) = indexed(200, 6).await;
    v.set("v00000", vec![0.0f32, 0.0, 0.0, 0.0, 0.0, 1.0])
        .await
        .unwrap();
    let stats = v.stats().await.unwrap();
    assert_eq!(stats.count, 200);
    assert_eq!(stats.indexed, 200);
    assert_eq!(stats.tombstones, 1);
    let found = v
        .near(vec![0.0f32, 0.0, 0.0, 0.0, 0.0, 1.0], Near::k(1))
        .await
        .unwrap();
    assert_eq!(found.hits[0].id, "v00000");
    assert!(v.rebuild().await.unwrap().nodes == 200);
    assert_eq!(v.stats().await.unwrap().tombstones, 0);
}

#[tokio::test]
async fn a_deleted_vector_leaves_the_graph_results() {
    let (_db, v) = indexed(150, 6).await;
    v.delete("v00001").await.unwrap();
    assert_eq!(v.stats().await.unwrap().tombstones, 1);
    let found = v
        .near(vec![0.5f32, 0.5, 0.5, 0.5, 0.5, 0.5], Near::k(200))
        .await
        .unwrap();
    assert!(found.hits.iter().all(|hit| hit.id != "v00001"));
    assert_eq!(found.hits.len(), 149);
}

#[tokio::test]
async fn the_index_survives_a_reopen_without_rebuilding() {
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir);
    {
        let db = Database::open(path.clone()).await.unwrap();
        let v = db
            .vectors_with(
                "emb",
                VectorOptions {
                    dim: Some(4),
                    exact_bytes: 8,
                    ..Default::default()
                },
            )
            .unwrap();
        for (id, vector) in random_vectors(120, 4, 5) {
            v.set(&id, vector).await.unwrap();
        }
        v.create_index().await.unwrap();
    }
    let db = Database::open(path).await.unwrap();
    let v = db.vectors("emb").unwrap();
    let found = v
        .near(vec![0.2f32, -0.1, 0.4, 0.3], Near::k(3))
        .await
        .unwrap();
    assert_eq!(found.hits.len(), 3);
    assert!(!found.stats.exact);
    assert_eq!(v.stats().await.unwrap().indexed, 120);
}

#[tokio::test]
async fn an_empty_collection_answers_with_nothing() {
    let db = database().await;
    let v = db
        .vectors_with(
            "emb",
            VectorOptions {
                dim: Some(4),
                exact_bytes: 8,
                ..Default::default()
            },
        )
        .unwrap();
    let report = v.create_index().await.unwrap();
    assert_eq!(report.nodes, 0);
    let found = v
        .near(vec![1.0f32, 0.0, 0.0, 0.0], Near::k(1))
        .await
        .unwrap();
    assert!(found.hits.is_empty());
    assert!(found.stats.exact);
}

#[tokio::test]
async fn rows_a_foreign_writer_added_are_not_silently_indexed() {
    let db = database().await;
    let v = db
        .vectors_with(
            "emb",
            VectorOptions {
                dim: Some(2),
                exact_bytes: 8,
                ..Default::default()
            },
        )
        .unwrap();
    v.create_index().await.unwrap();
    {
        let guard = db.connection.lock().await;
        for index in 0..3 {
            let mut bytes = Vec::new();
            for value in [1.0f32, index as f32] {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            guard
                .execute(
                    "INSERT INTO __beaver_vectors__ (collection, item_id, vector, metadata)
                     VALUES ('emb', ?1, ?2, NULL)",
                    rusqlite::params![format!("raw{index}"), bytes],
                )
                .unwrap();
        }
    }
    let error = v.near(vec![1.0f32, 0.0], Near::k(1)).await.unwrap_err();
    assert!(format!("{error}").contains("call create_index()"));
}

#[tokio::test]
async fn a_second_index_build_replaces_the_first() {
    let (_db, v) = indexed(100, 4).await;
    let first = v.create_index().await.unwrap();
    assert_eq!(first.nodes, 100);
    v.set("extra", vec![0.1f32, 0.2, 0.3, 0.4]).await.unwrap();
    let second = v.create_index().await.unwrap();
    assert_eq!(second.nodes, 101);
    assert_eq!(v.stats().await.unwrap().tombstones, 0);
}

// --- the recall contract ----------------------------------------------------

#[tokio::test]
async fn calibration_measures_the_graph_and_near_honours_it() {
    let (_db, v) = indexed(1500, 12).await;
    let curve = v.calibrate(10, 16).await.unwrap();
    assert_eq!(curve.k, 10);
    assert_eq!(curve.samples, 16);
    assert_eq!(curve.points.len(), 13);
    let last = curve.points.last().unwrap();
    assert!(last.recall >= 0.9, "top rung recall {}", last.recall);
    assert!(curve.points.iter().any(|point| point.recall > 0.5));
    assert!(curve.points.iter().all(|point| point.p95_us < 60_000_000));
    assert!(v.stats().await.unwrap().calibrated);
    assert!(!v.stats().await.unwrap().stale);

    let found = v
        .near(vec![0.1f32; 12], Near::recall(10, 0.9))
        .await
        .unwrap();
    assert_eq!(found.hits.len(), 10);
    assert!(!found.stats.exact);
    assert!(found.stats.recall_estimate.is_some());
    assert!(!found.stats.saturated);
    assert!(found.stats.ef >= 16);
}

#[tokio::test]
async fn a_recall_target_without_a_curve_names_the_fix() {
    let (_db, v) = indexed(300, 6).await;
    let error = v
        .near(vec![0.2f32; 6], Near::recall(5, 0.99))
        .await
        .unwrap_err();
    assert!(format!("{error}").contains("call calibrate"));
}

#[tokio::test]
async fn an_unreachable_target_reports_saturation_instead_of_pretending() {
    let (db, v) = indexed(300, 6).await;
    {
        let guard = db.connection.lock().await;
        guard
            .execute("DELETE FROM __beaver_vector_calibration__", [])
            .unwrap();
        for ef in [16, 32, 64, 128, 256, 512, 1024] {
            guard
                .execute(
                    "INSERT INTO __beaver_vector_calibration__
                     (collection,k,ef,recall,recall_sd,p95_us,samples,measured_at,count_at)
                     VALUES ('emb', 5, ?1, 0.40, 0.0, 900, 16, '0', 300)",
                    [ef],
                )
                .unwrap();
        }
    }
    let found = v
        .near(vec![0.2f32; 6], Near::recall(5, 0.99))
        .await
        .unwrap();
    assert!(found.stats.saturated);
    assert_eq!(found.stats.ef, 1024);
    assert_eq!(found.stats.recall_estimate, Some(0.4));
}

#[tokio::test]
async fn a_curve_goes_stale_when_the_collection_moves() {
    let (_db, v) = indexed(400, 6).await;
    v.calibrate(5, 8).await.unwrap();
    assert!(!v.stats().await.unwrap().stale);
    for index in 0..60 {
        v.set(&format!("late{index}"), vec![0.3f32; 6])
            .await
            .unwrap();
    }
    assert!(v.stats().await.unwrap().stale);
}

#[tokio::test]
async fn calibrating_the_exact_tier_is_refused() {
    let db = database().await;
    let v = db.vectors("small").unwrap();
    v.set("a", vec![1.0f32, 0.0]).await.unwrap();
    let error = v.calibrate(1, 4).await.unwrap_err();
    assert!(format!("{error}").contains("already exact"));
    // Below the budget the scan is exact, so a recall target is already met.
    let found = v
        .near(vec![1.0f32, 0.0], Near::recall(1, 0.99))
        .await
        .unwrap();
    assert!(found.stats.exact);
    assert_eq!(found.stats.recall_estimate, Some(1.0));
}

// --- filters ---------------------------------------------------------------

use crate::field_index::{Filter, Operator};
use serde_json::json;

fn eq(path: &str, value: serde_json::Value) -> Filter {
    Filter {
        path: path.to_owned(),
        operator: Operator::Eq,
        value,
    }
}

#[tokio::test]
async fn a_filter_restricts_an_exact_scan() {
    let db = database().await;
    let v = db.vectors("emb").unwrap();
    for (id, tag, vector) in [
        ("a", "alpha", vec![1.0f32, 0.0]),
        ("b", "beta", vec![0.9, 0.1]),
        ("c", "alpha", vec![0.5, 0.5]),
    ] {
        v.set_with(id, vector, Some(format!("{{\"tag\":\"{tag}\"}}")))
            .await
            .unwrap();
    }
    let found = v
        .near(
            vec![1.0f32, 0.0],
            Near::filtered(10, vec![eq("tag", json!("alpha"))]),
        )
        .await
        .unwrap();
    let ids: Vec<&str> = found.hits.iter().map(|hit| hit.id.as_str()).collect();
    assert_eq!(ids, vec!["a", "c"]);
    assert!(found.stats.exact);
    assert!(!found.stats.filter_walk);

    let none = v
        .near(
            vec![1.0f32, 0.0],
            Near::filtered(10, vec![eq("tag", json!("nope"))]),
        )
        .await
        .unwrap();
    assert!(none.hits.is_empty());
}

#[tokio::test]
async fn a_broad_filter_walks_and_a_selective_one_scans() {
    let db = database().await;
    let v = db
        .vectors_with(
            "emb",
            VectorOptions {
                dim: Some(16_384),
                exact_bytes: 8,
                m: 4,
                ef_construction: 24,
                ..Default::default()
            },
        )
        .unwrap();
    let mut rng = SplitMix64::new(77);
    for index in 0..100 {
        // 70 matching values are 4.6 MiB, above the 4 MiB scan budget.
        let tag = if index % 10 < 3 { "odd" } else { "even" };
        let vector = (0..16_384)
            .map(|_| (rng.next_f64() * 2.0 - 1.0) as f32)
            .collect::<Vec<f32>>();
        v.set_with(
            &format!("v{index:05}"),
            vector,
            Some(format!("{{\"tag\":\"{tag}\"}}")),
        )
        .await
        .unwrap();
    }
    v.create_index().await.unwrap();
    let query: Vec<f32> = (0..16_384).map(|index| 0.0001 * index as f32).collect();
    let broad = v
        .near(query, Near::filtered(5, vec![eq("tag", json!("even"))]))
        .await
        .unwrap();
    assert_eq!(broad.hits.len(), 5);
    assert!(broad.stats.filter_walk);
    assert!(!broad.stats.exact);

    // 30 matching values are 2 MiB: the filtered scan answers instead.
    let query: Vec<f32> = (0..16_384).map(|index| 0.0001 * index as f32).collect();
    let narrow = v
        .near(query, Near::filtered(5, vec![eq("tag", json!("odd"))]))
        .await
        .unwrap();
    assert_eq!(narrow.hits.len(), 5);
    assert!(!narrow.stats.filter_walk);
    assert!(narrow.stats.exact);
}

#[tokio::test]
async fn a_walk_that_keeps_too_few_falls_back_to_the_scan() {
    let db = database().await;
    let v = db
        .vectors_with(
            "emb",
            VectorOptions {
                dim: Some(16_384),
                metric: Metric::Euclid,
                exact_bytes: 8,
                m: 4,
                ef_construction: 24,
                ..Default::default()
            },
        )
        .unwrap();
    // Two camps: "far" at the first component -1, "near" at +1. A query at +1
    // filtered to "far" walks a region with no match, so the scan answers.
    let camp = |first: f32, index: usize| {
        let mut vector = vec![0.0f32; 16_384];
        vector[0] = first;
        vector[1] = index as f32 / 10_000.0;
        vector
    };
    for index in 0..35 {
        v.set_with(
            &format!("far{index:05}"),
            camp(-1.0, index),
            Some("{\"camp\":\"far\"}".to_owned()),
        )
        .await
        .unwrap();
        v.set_with(
            &format!("near{index:05}"),
            camp(1.0, index),
            Some("{\"camp\":\"near\"}".to_owned()),
        )
        .await
        .unwrap();
    }
    v.create_index().await.unwrap();
    let mut query = vec![0.0f32; 16_384];
    query[0] = 1.0;
    let found = v
        .near(query, Near::filtered(5, vec![eq("camp", json!("far"))]))
        .await
        .unwrap();
    assert_eq!(found.hits.len(), 5);
    assert!(found.hits.iter().all(|hit| hit.id.starts_with("far")));
    assert!(!found.stats.filter_walk);
}
