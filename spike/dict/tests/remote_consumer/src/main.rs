use beaver_db::Client;
use serde_json::{json, Value};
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

    println!("remote consumer: dict, blob, list, queue and log routes passed");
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
    assert_eq!(dict.fetch("missing", json!("fallback")).await?, json!("fallback"));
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
    assert_eq!(fetched.data, b"body");
    assert_eq!(
        fetched.metadata.as_deref().map(str::to_owned),
        Some(r#"{"kind":"sample"}"#.to_owned())
    );
    assert_eq!(blobs.count().await?, 2);

    let mut keys = blobs.keys().await?;
    keys.sort();
    assert_eq!(keys, vec!["meta".to_owned(), "sample".to_owned()]);
    let mut items = blobs.items().await?;
    items.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(items[0].0, "meta");
    assert_eq!(items[0].1, b"body");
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
    assert!(queue
        .get(true, Some(Duration::from_millis(50)))
        .await
        .is_err());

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
