use super::*;

#[cfg(test)]
mod checks {
    use super::*;

    #[tokio::test]
    async fn empty_store_round_trips() {
        let db = Database::open(":memory:".to_string()).await.unwrap();
        let blob = db.blob("files").unwrap();
        assert_eq!(blob.count().await.unwrap(), 0);
    }
}
