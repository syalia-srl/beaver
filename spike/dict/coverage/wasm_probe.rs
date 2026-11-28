#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn exercise_list() {
    use beaver_dict::Database;
    use serde_json::json;

    let database = Database::open(":memory:".into()).await.unwrap();
    let list = database.list("coverage");
    assert_eq!(list.count().await.unwrap(), 0);
    list.push(json!(1)).await.unwrap();
    list.prepend(json!(0)).await.unwrap();
    assert_eq!(list.get(0).await.unwrap(), json!(0));

    let transaction = database.transaction().await.unwrap();
    let scoped = transaction.list("coverage");
    scoped.push(json!(2)).await.unwrap();
    assert_eq!(scoped.count().await.unwrap(), 3);
    transaction.finish(false).await.unwrap();
    assert_eq!(list.count().await.unwrap(), 2);
    assert_eq!(list.pop().await.unwrap(), Some(json!(1)));
}
