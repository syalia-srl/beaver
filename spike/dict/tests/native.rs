use beaver_dict::{Database, Error};
use serde_json::{Value, json};

#[tokio::test]
async fn public_dictionary_contract() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let d = db.dict("contract");
    let cases: Vec<(String, Vec<Value>, Value)> =
        serde_json::from_str(include_str!("cases.json")).unwrap();
    for (op, args, expected) in cases {
        let key = args.first().and_then(Value::as_str).unwrap_or_default();
        let val = args.get(1).cloned().unwrap_or_default();
        let result = match op.as_str() {
            "set" => json!(d.set(key, val, None).await.unwrap()),
            "get" => d.get(key).await.unwrap(),
            "pop" => d.pop(key, val).await.unwrap(),
            "fetch" => d.fetch(key, val).await.unwrap(),
            "count" => json!(d.count().await.unwrap()),
            "contains" => json!(d.contains(key).await.unwrap()),
            "delete" => json!(d.delete(key).await.unwrap()),
            "clear" => json!(d.clear().await.unwrap()),
            _ => panic!("unknown case"),
        };
        assert_eq!(result, expected, "{op}");
    }
    let bulk = db.dict("bulk");
    bulk.set_batch(vec![("a".into(), json!(1), None)])
        .await
        .unwrap();
    assert!(
        bulk.set_batch(vec![
            ("b".into(), json!(2), None),
            ("c".into(), json!(3), Some(-1.))
        ])
        .await
        .is_err()
    );
    assert_eq!(bulk.keys().await.unwrap(), ["a"]);
    let tx = db.transaction().await.unwrap();
    tx.dict("contract").set("a", json!(3), None).await.unwrap();
    tx.finish(true).await.unwrap();
    let tx = db.transaction().await.unwrap();
    tx.dict("contract").delete("a").await.unwrap();
    tx.dict("other").set("b", json!(5), None).await.unwrap();
    drop(tx);
    assert_eq!(d.get("a").await.unwrap(), 3);
    assert!(matches!(
        db.dict("other").get("b").await,
        Err(Error::Missing(_))
    ));
}

#[tokio::test]
async fn sketch_flush_unions_independent_opens() {
    use beaver_dict::{Database, Sketch, SketchOptions};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sketch.db").to_string_lossy().into_owned();
    let left = Database::open(path.clone()).await.unwrap();
    let right = Database::open(path.clone()).await.unwrap();
    for (i, options) in [
        SketchOptions::default(),
        SketchOptions::membership_only(1_000, 0.01),
        SketchOptions::count_only(0.01),
    ]
    .into_iter()
    .flat_map(|options| [options, options.json()])
    .enumerate()
    {
        let name = format!("shape-{i}");
        let a = left.sketch(&name, options).unwrap();
        let b = right.sketch(&name, options).unwrap();
        let (first, second) = if i % 2 == 0 {
            (b"left".as_slice(), b"right".as_slice())
        } else {
            (b"\"left\"".as_slice(), b"\"right\"".as_slice())
        };
        a.add(first).await.unwrap();
        b.add(second).await.unwrap();
        a.flush().await.unwrap();
        b.flush().await.unwrap();
        // A clean flush from the first handle must not rewrite its old copy.
        a.flush().await.unwrap();
        let mut expected = Sketch::new(options).unwrap();
        expected.add(first);
        expected.add(second);
        let reopened = Database::open(path.clone()).await.unwrap();
        assert!(
            reopened
                .sketch_value(&name)
                .await
                .unwrap()
                .unwrap()
                .to_bytes()
                == expected.to_bytes(),
            "lost an acknowledged add in {name}"
        );

        a.add(first).await.unwrap();
        b.clear().await.unwrap();
        a.flush().await.unwrap();
        let mut after_clear = Sketch::new(options).unwrap();
        after_clear.add(first);
        assert!(
            reopened
                .sketch_value(&name)
                .await
                .unwrap()
                .unwrap()
                .to_bytes()
                == after_clear.to_bytes(),
            "resurrected a cleared add in {name}"
        );
    }
}

#[tokio::test]
async fn sketch_flush_cancellation_preserves_pending_through_rollback_and_retry() {
    use beaver_dict::{Database, Error, Sketch, SketchOptions};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sketch.db").to_string_lossy().into_owned();
    let db = Database::open_with_timeout(path.clone(), Duration::from_millis(100))
        .await
        .unwrap();
    let other = Database::open(path.clone()).await.unwrap();
    for (i, options) in [
        SketchOptions::default(),
        SketchOptions::membership_only(1_000, 0.01),
        SketchOptions::count_only(0.01),
    ]
    .into_iter()
    .flat_map(|options| [options, options.json()])
    .enumerate()
    {
        let name = format!("shape-{i}");
        let items: [&[u8]; 3] = if i % 2 == 0 {
            [b"pending", b"rolled back", b"abandoned"]
        } else {
            [br#""pending""#, br#""rolled back""#, br#""abandoned""#]
        };
        let [pending, rolled_back, dropped] = items;
        let sketch = db.sketch(&name, options).unwrap();
        sketch.add(pending).await.unwrap();
        let held = other.transaction().await.unwrap();
        let mut flush = Box::pin(sketch.flush());
        assert!(futures_lite::future::poll_once(&mut flush).await.is_none());
        drop(flush);
        assert!(matches!(sketch.flush().await, Err(Error::LockTimeout)));
        held.finish(false).await.unwrap();
        assert_eq!(sketch.stats().await.unwrap().pending, 1);
        assert!(other.sketch_value(&name).await.unwrap().is_none());

        let tx = db.transaction().await.unwrap();
        let scoped = tx.sketch(&name, options).unwrap();
        scoped.add(rolled_back).await.unwrap();
        scoped.flush().await.unwrap();
        tx.finish(false).await.unwrap();
        assert!(matches!(
            scoped.add(b"closed").await,
            Err(Error::SessionClosed)
        ));
        let abandoned = db.transaction().await.unwrap();
        let abandoned_sketch = abandoned.sketch(&name, options).unwrap();
        abandoned_sketch.add(dropped).await.unwrap();
        abandoned_sketch.flush().await.unwrap();
        drop(abandoned);
        assert_eq!(sketch.stats().await.unwrap().pending, 1);
        db.flush_sketches().await.unwrap();
        let reopened = Database::open(path.clone()).await.unwrap();
        let persisted = reopened.sketch_value(&name).await.unwrap().unwrap();
        let mut expected = Sketch::new(options).unwrap();
        expected.add(pending);
        assert!(persisted.to_bytes() == expected.to_bytes(), "{name}");
    }
}
