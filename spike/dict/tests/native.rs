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
