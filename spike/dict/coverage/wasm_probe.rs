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

    let sealed = database
        .encrypted_dict("sealed", "fixture".into())
        .await
        .unwrap();
    sealed
        .set("message", json!({"count": 7}), None)
        .await
        .unwrap();
    drop(sealed);
    let reopened = database
        .encrypted_dict("sealed", "fixture".into())
        .await
        .unwrap();
    assert_eq!(reopened.get("message").await.unwrap(), json!({"count": 7}));
    assert!(matches!(
        database.dict("sealed").get("message").await,
        Err(beaver_dict::Error::CredentialsRequired)
    ));

    let held = database.transaction().await.unwrap();
    assert!(matches!(
        database
            .session_with_timeout(None, std::time::Duration::from_millis(20))
            .await,
        Err(beaver_dict::Error::LockTimeout)
    ));
    held.finish(false).await.unwrap();
    assert_eq!(list.count().await.unwrap(), 1);

    let sqlite = rusqlite::Connection::open_in_memory().unwrap();
    sqlite
        .execute_batch("CREATE TABLE t (n); INSERT INTO t VALUES (1), (2)")
        .unwrap();
    let mut statement = sqlite.prepare("SELECT n FROM t").unwrap();
    let mut rows = statement.query([]).unwrap();
    assert_eq!(rows.next().unwrap().unwrap().get::<_, i32>(0).unwrap(), 1);
    let error = sqlite.execute_batch("DROP TABLE t").unwrap_err();
    assert_eq!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseLocked)
    );
    assert!(matches!(
        beaver_dict::Error::from(error),
        beaver_dict::Error::LockTimeout
    ));
    drop(rows);
    sqlite.execute_batch("DROP TABLE t").unwrap();
}
