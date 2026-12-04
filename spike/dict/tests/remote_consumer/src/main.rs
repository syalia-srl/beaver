use beaver_db::{
    C2_OPERATIONS, Client, Doc, Error, Filter, Metric, Near, Operator, Order, ScoredDoc,
    SketchOptions, VectorOptions,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;
use tokio::sync::oneshot;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let url = args.next().expect("server URL");
    let auth_url = args.next().expect("authenticated server URL");
    let read_only_url = args.next().expect("read-only server URL");
    let api_key = std::env::var("CONSUMER_API_KEY").expect("CONSUMER_API_KEY");
    let read_only_key = std::env::var("CONSUMER_READ_ONLY_KEY").expect("CONSUMER_READ_ONLY_KEY");

    let client = Client::new(url)?;

    check_dict(&client).await?;
    check_blob(&client).await?;
    check_list(&client).await?;
    check_queue(&client).await?;
    check_log(&client).await?;
    check_sketch(&client).await?;
    check_docs(&client).await?;
    check_vectors(&client).await?;
    check_auth(&auth_url, &api_key).await?;
    check_read_only(&read_only_url, &read_only_key).await?;
    check_c2_refusals().await?;
    check_cancellation().await?;

    // The installed CLI reads this value directly from the server's SQLite file.
    client
        .dict("remote-consumer")
        .set("value", json!(42), None)
        .await?;

    println!(
        "remote consumer: every family route, bearer auth, read-only denial, \
         C2 refusal and cancellation passed"
    );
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

async fn check_auth(url: &str, api_key: &str) -> Result<(), Box<dyn std::error::Error>> {
    let authorized = Client::with_api_key(url, api_key)?;
    let dict = authorized.dict("remote-consumer-auth");
    dict.clear().await?;
    dict.set("guarded", json!("original"), None).await?;
    assert_eq!(dict.get("guarded").await?, json!("original"));
    assert_eq!(dict.count().await?, 1);

    let wrong = Client::with_api_key(url, "wrong-consumer-key")?;
    let absent = Client::new(url)?;
    for client in [&wrong, &absent] {
        let dict = client.dict("remote-consumer-auth");
        assert_auth_refusal(
            dict.set("guarded", json!("tampered"), None)
                .await
                .unwrap_err(),
        );
        assert_auth_refusal(dict.get("guarded").await.unwrap_err());
        assert_auth_refusal(dict.clear().await.unwrap_err());
    }

    assert_eq!(dict.get("guarded").await?, json!("original"));
    assert_eq!(dict.count().await?, 1);
    Ok(())
}

fn assert_auth_refusal(error: Error) {
    match error {
        Error::Remote {
            status,
            error,
            message,
            detail,
        } => {
            assert_eq!(status, 401, "wrong refusal status");
            assert_eq!(error, "AuthError");
            assert!(message.contains("bearer token"), "message: {message}");
            assert!(detail.is_none());
        }
        other => panic!("expected a clean 401 AuthError refusal, got {other:?}"),
    }
}

async fn check_read_only(url: &str, api_key: &str) -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::with_api_key(url, api_key)?;
    let dict = client.dict("remote-consumer-readonly");
    assert_eq!(dict.get("seed").await?, json!("seed-value"));
    assert_eq!(dict.count().await?, 1);

    match dict.set("seed", json!("changed"), None).await.unwrap_err() {
        Error::Remote {
            status,
            error,
            message,
            ..
        } => {
            assert_eq!(status, 403, "wrong read-only refusal status");
            assert_eq!(error, "BeaverReadOnlyError");
            assert!(message.contains("read-only"), "message: {message}");
            assert!(
                message.contains("writes are not allowed"),
                "message: {message}"
            );
        }
        other => panic!("expected a typed read-only refusal, got {other:?}"),
    }

    assert_eq!(dict.get("seed").await?, json!("seed-value"));
    assert_eq!(dict.count().await?, 1);
    Ok(())
}

async fn check_c2_refusals() -> Result<(), Box<dyn std::error::Error>> {
    // Port 1 refuses connections. A C2 proxy that tried the wire would return
    // Error::Http here instead of the typed local-only refusal.
    let client = Client::builder("http://127.0.0.1:1")
        .timeout(Duration::from_millis(250))
        .build()?;
    let graph = client.graph("remote-consumer-c2")?;
    let channel = client.channel("remote-consumer-c2")?;
    let lock = client.lock("remote-consumer-c2")?;
    let events = client.events("remote-consumer-c2")?;

    // detach needs a handle from a local bus, so open one disposable local
    // database. The remote proxy must refuse before it looks at the handle.
    let local_path = std::env::temp_dir().join(format!("beaver-c2-{}.db", std::process::id()));
    let local_path = local_path.to_string_lossy().into_owned();
    let local = beaver_db::Database::open(local_path.clone()).await?;
    let local_events = local.events("remote-consumer-c2")?;
    let handler = local_events.attach("probe", |_| Ok(())).await?;

    type PendingCall<'a> =
        std::pin::Pin<Box<dyn std::future::Future<Output = beaver_db::Result<()>> + 'a>>;
    let checks: Vec<(&str, PendingCall<'_>)> = vec![
        (
            "graph.link",
            Box::pin(async {
                graph
                    .link("a".into(), "b".into(), "edge".into(), None)
                    .await
                    .map(|_| ())
            }),
        ),
        (
            "graph.unlink",
            Box::pin(async { graph.unlink("a", "b", "edge").await.map(|_| ()) }),
        ),
        (
            "graph.linked",
            Box::pin(async { graph.linked("a", "b", "edge").await.map(|_| ()) }),
        ),
        (
            "graph.get",
            Box::pin(async { graph.get("a", "b", "edge").await.map(|_| ()) }),
        ),
        (
            "graph.children",
            Box::pin(async { graph.children("a", None).await.map(|_| ()) }),
        ),
        (
            "graph.parents",
            Box::pin(async { graph.parents("b", None).await.map(|_| ()) }),
        ),
        (
            "graph.edges",
            Box::pin(async { graph.edges("a", None).await.map(|_| ()) }),
        ),
        (
            "graph.count",
            Box::pin(async { graph.count().await.map(|_| ()) }),
        ),
        (
            "graph.clear",
            Box::pin(async { graph.clear().await.map(|_| ()) }),
        ),
        (
            "channel.publish",
            Box::pin(async { channel.publish(&json!({"n": 1})).await.map(|_| ()) }),
        ),
        (
            "channel.listen",
            Box::pin(async { channel.listen().await.map(|_| ()) }),
        ),
        (
            "channel.history",
            Box::pin(async { channel.history(10).await.map(|_| ()) }),
        ),
        (
            "channel.clear",
            Box::pin(async { channel.clear().await.map(|_| ()) }),
        ),
        (
            "channel.count",
            Box::pin(async { channel.count().await.map(|_| ()) }),
        ),
        (
            "lock.renew",
            Box::pin(async { lock.renew(None).await.map(|_| ()) }),
        ),
        (
            "lock.clear",
            Box::pin(async { lock.clear().await.map(|_| ()) }),
        ),
        (
            "lock.acquire",
            Box::pin(async { lock.acquire(false).await.map(|_| ()) }),
        ),
        (
            "lock.release",
            Box::pin(async { lock.release().await.map(|_| ()) }),
        ),
        (
            "events.attach",
            Box::pin(async { events.attach("probe", |_| {}).await.map(|_| ()) }),
        ),
        (
            "events.detach",
            Box::pin(async { events.detach(&handler).await.map(|_| ()) }),
        ),
        (
            "events.emit",
            Box::pin(async { events.emit("probe", &json!({"n": 1})).await.map(|_| ()) }),
        ),
    ];

    assert_eq!(checks.len(), C2_OPERATIONS.len());
    for (manager, operation) in C2_OPERATIONS {
        let expected = format!("{manager}.{operation}");
        assert!(
            checks.iter().any(|(name, _)| *name == expected.as_str()),
            "C2 matrix is missing {expected}"
        );
    }
    for (name, call) in checks {
        assert_c2_refusal(name, call.await);
    }

    handler.off();
    local_events.close();
    drop(local);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{local_path}{suffix}"));
    }
    Ok(())
}

fn assert_c2_refusal(name: &str, result: beaver_db::Result<()>) {
    let (manager, operation) = name.split_once('.').expect("manager.operation");
    match result {
        Err(Error::LocalOnly(message)) => {
            assert!(message.contains("decision C2"), "{name}: {message}");
            assert!(message.contains(manager), "{name}: {message}");
            assert!(message.contains(operation), "{name}: {message}");
        }
        Err(other) => panic!("{name} reached the wire or failed unexpectedly: {other:?}"),
        Ok(()) => panic!("{name} unexpectedly succeeded"),
    }
}

async fn check_cancellation() -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let address = listener.local_addr()?;
    let (in_flight_tx, in_flight_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();

    let gate = std::thread::spawn(move || -> std::io::Result<()> {
        let (mut first, _) = listener.accept()?;
        first.set_read_timeout(Some(Duration::from_secs(5)))?;
        read_request(&mut first)?;
        let _ = in_flight_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
        drop(first);

        let (mut second, _) = listener.accept()?;
        second.set_read_timeout(Some(Duration::from_secs(5)))?;
        read_request(&mut second)?;
        write_json(&mut second, "7")
    });

    let client = Client::builder(format!("http://{address}"))
        .timeout(Duration::from_secs(10))
        .build()?;
    let dict = client.dict("remote-consumer-cancel");
    let mut pending = Box::pin(dict.count());
    tokio::select! {
        result = &mut pending => panic!("request completed before cancellation: {result:?}"),
        seen = in_flight_rx => seen.expect("the gate saw the outstanding request"),
    }
    drop(pending);
    release_tx.send(())?;

    let reused = tokio::time::timeout(Duration::from_secs(5), dict.count()).await??;
    assert_eq!(reused, 7);
    match gate.join() {
        Ok(result) => result?,
        Err(_) => panic!("cancellation gate thread panicked"),
    }
    Ok(())
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<()> {
    let mut buffer = [0u8; 1024];
    let mut seen = Vec::new();
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "request ended before its headers",
            ));
        }
        seen.extend_from_slice(&buffer[..read]);
        if seen.windows(4).any(|window| window == b"\r\n\r\n") {
            return Ok(());
        }
    }
}

fn write_json(stream: &mut TcpStream, body: &str) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{}",
        body.len(),
        body
    )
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
