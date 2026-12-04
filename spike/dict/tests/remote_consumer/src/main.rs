use beaver_db::{
    Client, Doc, Filter, Metric, Near, Operator, Order, ScoredDoc, SketchOptions, VectorOptions,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::Duration;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::args().nth(1).expect("server URL");
    let client = Client::new(url)?;

    check_dict(&client).await?;
    check_blob(&client).await?;
    check_list(&client).await?;
    check_queue(&client).await?;
    check_log(&client).await?;
    check_sketch(&client).await?;
    check_docs(&client).await?;
    check_vectors(&client).await?;

    // The installed CLI reads this value directly from the server's SQLite file.
    client
        .dict("remote-consumer")
        .set("value", json!(42), None)
        .await?;

    println!("remote consumer: every family route passed");
    Ok(())
}

async fn check_dict(client: &Client) -> Result<(), Box<dyn std::error::Error>> {
    let dict = client.dict("remote-consumer-dict");
    dict.clear().await?;
    assert_eq!(dict.count().await?, 0);

    dict.set("value", json!(42), None).await?;
    assert_eq!(dict.get("value").await?, json!(42));
    assert!(dict.contains("value").await?);
    assert_eq!(dict.count().await?, 1);
    assert_eq!(
        dict.fetch("missing", json!("fallback")).await?,
        json!("fallback")
    );
    assert_eq!(dict.pop("missing", json!(7)).await?, json!(7));

    dict.set("short", json!("lived"), Some(60.0)).await?;
    assert_eq!(dict.pop("short", Value::Null).await?, json!("lived"));
    dict.delete("value").await?;
    assert!(!dict.contains("value").await?);
    dict.clear().await?;
    assert_eq!(dict.count().await?, 0);
    Ok(())
}

async fn check_blob(client: &Client) -> Result<(), Box<dyn std::error::Error>> {
    let blobs = client.blob("remote-consumer-blob")?;
    blobs.clear().await?;
    assert_eq!(blobs.count().await?, 0);

    let payload: Vec<u8> = (0..=255).collect();
    blobs.set("sample", &payload).await?;
    assert_eq!(blobs.get("sample").await?, payload);
    assert!(blobs.contains("sample").await?);

    blobs
        .put("meta", b"body", Some(json!({"kind": "sample"})))
        .await?;
    let fetched = blobs.fetch("meta").await?;
    assert_eq!(fetched.key, "meta");
    assert_eq!(fetched.data, b"body".to_vec());
    assert_eq!(fetched.metadata.as_deref(), Some(r#"{"kind":"sample"}"#));
    assert_eq!(blobs.count().await?, 2);

    let mut keys = blobs.keys().await?;
    keys.sort();
    assert_eq!(keys, vec!["meta".to_owned(), "sample".to_owned()]);
    let mut items = blobs.items().await?;
    items.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(items[0].0, "meta");
    assert_eq!(items[0].1, b"body".to_vec());
    assert_eq!(items[1].0, "sample");
    assert_eq!(items[1].1, payload);

    blobs.delete("meta").await?;
    assert!(!blobs.contains("meta").await?);
    blobs.clear().await?;
    assert_eq!(blobs.count().await?, 0);
    Ok(())
}

async fn check_list(client: &Client) -> Result<(), Box<dyn std::error::Error>> {
    let values = client.list("remote-consumer-list");
    values.clear().await?;
    assert_eq!(values.count().await?, 0);
    assert_eq!(values.pop().await?, None);
    assert_eq!(values.deque().await?, None);

    values.push(json!(2)).await?;
    values.push(json!(3)).await?;
    values.prepend(json!(1)).await?;
    values.insert(1, json!(9)).await?;
    let observed: Vec<Value> = {
        let mut out = Vec::new();
        for index in 0..4 {
            out.push(values.get(index).await?);
        }
        out
    };
    assert_eq!(observed, vec![json!(1), json!(9), json!(2), json!(3)]);
    assert_eq!(values.get(-1).await?, json!(3));
    assert!(values.contains(json!(9)).await?);
    assert!(!values.contains(json!(8)).await?);
    assert_eq!(values.count().await?, 4);

    values.set(0, json!(7)).await?;
    assert_eq!(values.get(0).await?, json!(7));
    assert_eq!(values.pop().await?, Some(json!(3)));
    assert_eq!(values.deque().await?, Some(json!(7)));
    values.delete(0).await?;
    assert_eq!(values.count().await?, 1);
    assert_eq!(values.get(0).await?, json!(2));

    values.clear().await?;
    assert_eq!(values.count().await?, 0);
    assert_eq!(values.pop().await?, None);
    assert_eq!(values.deque().await?, None);
    Ok(())
}

async fn check_queue(client: &Client) -> Result<(), Box<dyn std::error::Error>> {
    let queue = client.queue("remote-consumer-queue")?;
    queue.clear().await?;
    assert_eq!(queue.count().await?, 0);
    assert_eq!(queue.peek().await?, None);

    queue.put(json!({"n": "second"}), 1.0).await?;
    queue.put(json!({"n": "first"}), 1.0).await?;
    queue.put(json!({"n": "high"}), 2.0).await?;

    let peeked = queue.peek().await?.expect("queued item");
    assert_eq!(peeked.priority, 1.0);
    assert!(peeked.timestamp > 0.0);
    assert_eq!(peeked.data, json!({"n": "second"}));
    assert_eq!(queue.count().await?, 3);

    let second = queue.get(true, None).await?;
    let first = queue.get(false, None).await?;
    assert_eq!(second.data, json!({"n": "second"}));
    assert_eq!(first.data, json!({"n": "first"}));
    assert!(second.timestamp <= first.timestamp);
    assert_eq!(queue.get(false, None).await?.data, json!({"n": "high"}));

    assert!(queue.get(false, None).await.is_err());
    assert!(
        queue
            .get(true, Some(Duration::from_millis(50)))
            .await
            .is_err()
    );

    queue.clear().await?;
    assert_eq!(queue.count().await?, 0);
    Ok(())
}

async fn check_log(client: &Client) -> Result<(), Box<dyn std::error::Error>> {
    let log = client.log("remote-consumer-log")?;
    log.clear().await?;
    assert_eq!(log.count().await?, 0);
    assert_eq!(log.range(None, None, None).await?, Vec::new());
    assert_eq!(log.indexes().await?, Vec::new());

    log.log(json!({"n": 2}), Some(20.0)).await?;
    log.log(json!({"n": 1}), Some(10.0)).await?;

    let rows = log.range(None, None, None).await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].timestamp, 10.0);
    assert_eq!(rows[0].data, json!({"n": 1}));
    assert_eq!(rows[1].timestamp, 20.0);
    assert_eq!(rows[1].data, json!({"n": 2}));

    let limited = log.range(Some(10.0), Some(20.0), Some(1)).await?;
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].timestamp, 10.0);
    assert_eq!(limited[0].data, json!({"n": 1}));
    assert_eq!(log.count().await?, 2);

    log.clear().await?;
    assert_eq!(log.count().await?, 0);
    assert_eq!(log.range(None, None, None).await?, Vec::new());
    Ok(())
}

async fn check_sketch(client: &Client) -> Result<(), Box<dyn std::error::Error>> {
    let seen = client.sketch(
        "remote-consumer-sketch",
        SketchOptions {
            capacity: 10_000,
            ..SketchOptions::default()
        },
    )?;
    assert_eq!(seen.count().await?, 0);
    assert!(!seen.contains("alpha").await?);

    seen.add("alpha").await?;
    seen.add("beta").await?;
    assert!(seen.contains("alpha").await?);
    assert!(seen.contains("beta").await?);
    assert!(!seen.contains("gamma").await?);
    assert!((1..=4).contains(&seen.count().await?));

    seen.clear().await?;
    assert_eq!(seen.count().await?, 0);
    assert!(!seen.contains("alpha").await?);

    // The add stays buffered until the server flushes or closes, which is the
    // native contract rather than something the wire should change.
    seen.add("durable").await?;
    Ok(())
}

async fn check_docs(client: &Client) -> Result<(), Box<dyn std::error::Error>> {
    let documents = client.docs("remote-consumer-docs")?;
    documents.clear().await?;
    assert_eq!(documents.count().await?, 0);

    let alpha = documents
        .index_raw(
            Some("a"),
            json!({"title": "alpha beta", "rank": 2}).to_string(),
            true,
            true,
        )
        .await?;
    assert_eq!(alpha.id, "a");
    assert_eq!(doc_body(&alpha), json!({"title": "alpha beta", "rank": 2}));
    documents
        .index_raw(
            Some("b"),
            json!({"title": "alpha", "rank": 1}).to_string(),
            true,
            false,
        )
        .await?;
    documents
        .index_raw(
            Some("c"),
            json!({"title": "beta gamma", "rank": 3}).to_string(),
            true,
            false,
        )
        .await?;
    let generated = documents
        .index_raw(
            None,
            json!({"title": "delta", "rank": 4}).to_string(),
            true,
            false,
        )
        .await?;
    assert!(!generated.id.is_empty());
    assert_ne!(generated.id, "a");

    assert_eq!(
        doc_body(&documents.get("a").await?),
        json!({"title": "alpha beta", "rank": 2})
    );
    let many = documents
        .get_many(vec!["c".to_owned(), "a".to_owned(), "b".to_owned()])
        .await?;
    let ids: Vec<_> = many.iter().map(|doc| doc.id.as_str()).collect();
    assert_eq!(ids, vec!["a", "b", "c"]);

    let fts = documents.query().fts("alpha", Vec::new()).execute().await?;
    assert_eq!(doc_ids(&fts), vec!["b", "a"]);
    let fuzzy = documents.query().fuzzy("alpa").execute().await?;
    assert_eq!(doc_ids(&fuzzy), vec!["a"]);
    assert_eq!(fuzzy[0].score, Some(1.0));

    let filtered = documents
        .query()
        .filter(Filter {
            path: "rank".to_owned(),
            operator: Operator::Gt,
            value: json!(1),
        })
        .sort("rank", Order::Desc)
        .execute()
        .await?;
    assert_eq!(doc_ids(&filtered), vec![generated.id.as_str(), "c", "a"]);
    assert_eq!(doc_ranks(&filtered), vec![4, 3, 2]);
    assert!(filtered.iter().all(|row| row.score.is_none()));

    let built = documents
        .query()
        .fts("beta", Vec::new())
        .filter(Filter {
            path: "rank".to_owned(),
            operator: Operator::Ge,
            value: json!(2),
        })
        .sort("rank", Order::Asc)
        .limit(1)
        .offset(1)
        .execute()
        .await?;
    assert_eq!(doc_ids(&built), vec!["c"]);

    let epsilon = documents
        .index_raw(
            None,
            json!({"title": "epsilon", "rank": 3}).to_string(),
            true,
            false,
        )
        .await?;
    let zeta = documents
        .index_raw(
            None,
            json!({"title": "zeta", "rank": 2}).to_string(),
            true,
            false,
        )
        .await?;
    let tied = documents
        .query()
        .filter(Filter {
            path: "rank".to_owned(),
            operator: Operator::Gt,
            value: json!(1),
        })
        .sort("rank", Order::Desc)
        .execute()
        .await?;
    assert_eq!(doc_ranks(&tied), vec![4, 3, 3, 2, 2]);
    let tied_ids: BTreeSet<&str> = tied.iter().map(|row| row.id.as_str()).collect();
    let expected: BTreeSet<&str> = [
        generated.id.as_str(),
        epsilon.id.as_str(),
        zeta.id.as_str(),
        "a",
        "c",
    ]
    .into_iter()
    .collect();
    assert_eq!(tied_ids, expected);

    documents.drop("a").await?;
    assert!(documents.get("a").await.is_err());
    assert_eq!(documents.count().await?, 5);
    documents.clear().await?;
    assert_eq!(documents.count().await?, 0);
    Ok(())
}

async fn check_vectors(client: &Client) -> Result<(), Box<dyn std::error::Error>> {
    let vectors = client.vectors_with(
        "remote-consumer-vectors",
        VectorOptions {
            dim: Some(3),
            metric: Metric::Cosine,
            ..VectorOptions::default()
        },
    )?;
    vectors.clear().await?;

    vectors
        .set_with("a", vec![1.0, 0.0, 0.0], Some(r#"{"n":1}"#))
        .await?;
    vectors
        .set_with("b", vec![0.0, 1.0, 0.0], Some(r#"{"n":2}"#))
        .await?;
    vectors
        .set_with("c", vec![0.9, 0.1, 0.0], Some(r#"{"n":3}"#))
        .await?;
    assert_eq!(vectors.count().await?, 3);

    assert_eq!(vectors.get("a").await?, vec![1.0, 0.0, 0.0]);
    let item = vectors.fetch("a").await?;
    assert_eq!(item.id, "a");
    assert_eq!(item.vector, vec![1.0, 0.0, 0.0]);
    assert_eq!(
        item.metadata.as_deref().map(parse_json).transpose()?,
        Some(json!({"n": 1}))
    );
    assert_eq!(item.score, 0.0);

    let search = vectors.near(vec![1.0, 0.0, 0.0], Near::exact(3)).await?;
    assert_eq!(hit_ids(&search.hits), vec!["a", "c", "b"]);
    assert_eq!(search.hits[0].distance, 0.0);
    assert_eq!(search.hits[0].score, 0.0);
    assert!(search.hits[1].distance > 0.0);
    assert!(search.hits[1].score > 0.0);
    assert!(search.hits[1].vector[0] > 0.8);
    assert!(search.stats.exact);
    assert_eq!(search.stats.ef, 0);
    assert_eq!(search.stats.visited, 3);

    let filtered = vectors
        .near(
            vec![1.0, 0.0, 0.0],
            Near {
                k: 3,
                recall: None,
                exact: true,
                filters: vec![Filter {
                    path: "n".to_owned(),
                    operator: Operator::Ge,
                    value: json!(2),
                }],
                candidate_ids: None,
            },
        )
        .await?;
    assert_eq!(hit_ids(&filtered.hits), vec!["c", "b"]);

    let candidates = vectors
        .near(
            vec![1.0, 0.0, 0.0],
            Near {
                k: 3,
                recall: None,
                exact: true,
                filters: Vec::new(),
                candidate_ids: Some(vec!["a".to_owned(), "c".to_owned()]),
            },
        )
        .await?;
    assert_eq!(hit_ids(&candidates.hits), vec!["a", "c"]);

    let recalled = vectors
        .near(vec![1.0, 0.0, 0.0], Near::recall(2, 1.0))
        .await?;
    assert_eq!(recalled.hits.len(), 2);
    assert_eq!(recalled.stats.recall_estimate, Some(1.0));

    vectors.delete("b").await?;
    assert_eq!(vectors.count().await?, 2);
    assert_eq!(
        hit_ids(&vectors.near(vec![1.0, 0.0, 0.0], Near::k(3)).await?.hits),
        vec!["a", "c"]
    );

    vectors.clear().await?;
    assert_eq!(vectors.count().await?, 0);
    Ok(())
}

fn doc_body(document: &Doc) -> Value {
    serde_json::from_str(&document.body).expect("stored document body is JSON")
}

fn parse_json(raw: &str) -> Result<Value, serde_json::Error> {
    serde_json::from_str(raw)
}

fn doc_ids(rows: &[ScoredDoc]) -> Vec<&str> {
    rows.iter().map(|row| row.id.as_str()).collect()
}

fn doc_ranks(rows: &[ScoredDoc]) -> Vec<i64> {
    rows.iter()
        .map(|row| {
            doc_body(&Doc {
                id: row.id.clone(),
                body: row.body.clone(),
            })["rank"]
                .as_i64()
                .expect("document rank is an integer")
        })
        .collect()
}

fn hit_ids(hits: &[beaver_db::Hit]) -> Vec<&str> {
    hits.iter().map(|hit| hit.id.as_str()).collect()
}
