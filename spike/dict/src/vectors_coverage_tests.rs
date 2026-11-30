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
