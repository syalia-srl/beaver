use super::*;
use rusqlite::Connection;
use serde_json::json;

#[test]
fn bump_advances_normal_large_negative_and_exhausted_values() {
    assert_eq!(bump(10.0), Some(10.000001));
    let large = 1e300;
    let next = bump(large).unwrap();
    assert!(next > large && next.is_finite());
    assert_eq!(bump(0.0), Some(0.000001));
    assert_eq!(bump(-1.0), Some(-0.999999));
    assert_eq!(bump(f64::MAX), None);
    assert_eq!(bump(f64::INFINITY), None);
}

#[test]
fn timestamp_validation_and_clock() {
    assert!(validate_timestamp(0.0).is_ok());
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(matches!(validate_timestamp(value), Err(Error::Invalid(_))));
    }
    assert!(now().unwrap().is_finite());
}

#[test]
fn order_and_range_builder_cover_both_directions() {
    assert_eq!(Order::parse("asc").unwrap(), Order::Asc);
    assert_eq!(Order::parse("DESC").unwrap(), Order::Desc);
    assert!(Order::parse("sideways").is_err());
    let range = LogRange::new()
        .start(1.0)
        .end(2.0)
        .limit(3)
        .offset(4)
        .order(Order::Desc)
        .filter(Filter {
            path: "a".into(),
            operator: Operator::Eq,
            value: json!(1),
        });
    assert_eq!(range.start, Some(1.0));
    assert_eq!(range.end, Some(2.0));
    assert_eq!(range.limit, Some(3));
    assert_eq!(range.offset, Some(4));
    assert_eq!(range.order, Order::Desc);
    assert_eq!(range.filters.len(), 1);
    assert_eq!(LogRange::default(), LogRange::new());
}

#[test]
fn cancel_token_latches() {
    let cancel = CancelToken::new();
    assert!(!cancel.is_cancelled());
    cancel.cancel();
    assert!(cancel.is_cancelled());
    assert!(cancel.clone().is_cancelled());
}

#[test]
fn duplicate_detection_accepts_primary_and_unique_constraints() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE t (a TEXT, b REAL, PRIMARY KEY (a, b));
             INSERT INTO t VALUES ('x', 1.0);",
        )
        .unwrap();
    let error = connection
        .execute("INSERT INTO t VALUES ('x', 1.0)", [])
        .unwrap_err();
    assert!(duplicate(&error));

    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch("CREATE TABLE t (a TEXT UNIQUE); INSERT INTO t VALUES ('x');")
        .unwrap();
    let error = connection
        .execute("INSERT INTO t VALUES ('x')", [])
        .unwrap_err();
    assert!(duplicate(&error));

    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch("CREATE TABLE t (a TEXT NOT NULL);")
        .unwrap();
    let error = connection
        .execute("INSERT INTO t VALUES (NULL)", [])
        .unwrap_err();
    assert!(!duplicate(&error));
}

#[test]
fn duplicate_helper_rejects_non_sqlite_errors() {
    assert!(!duplicate(&rusqlite::Error::QueryReturnedNoRows));
}

#[tokio::test]
async fn raw_invalid_payload_degrades_complete_instead_of_failing() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let log = db.indexed_log("audit", vec!["actor".into()]).unwrap();
    log.append_at(json!({"actor": "alex"}), Some(1.0))
        .await
        .unwrap();
    log.reindex(None).await.unwrap();
    assert!(log.indexes().await.unwrap()[0].complete);
    log.append_raw("NaN".into(), Some(2.0)).await.unwrap();
    let indexes = log.indexes().await.unwrap();
    assert!(!indexes[0].complete);
    assert_eq!(log.count().await.unwrap(), 2);
}

#[tokio::test]
async fn append_raw_if_empty_batch_and_empty_reindex_are_noops() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let log = db.log("audit").unwrap();
    log.append_batch_raw(Vec::new()).await.unwrap();
    assert_eq!(log.count().await.unwrap(), 0);
    assert_eq!(log.reindex(None).await.unwrap(), 0);
    assert_eq!(log.reindex(Some(Vec::new())).await.unwrap(), 0);
    assert!(log.indexes().await.unwrap().is_empty());
}

#[tokio::test]
async fn append_batch_typed_and_append_typed_paths() {
    #[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
    struct Model {
        name: String,
    }
    let db = Database::open(":memory:".into()).await.unwrap();
    let log = db.log("typed").unwrap();
    log.append_typed(Model { name: "one".into() })
        .await
        .unwrap();
    log.append_typed_at(Model { name: "two".into() }, Some(5.0))
        .await
        .unwrap();
    log.append_batch_typed(vec![
        (
            Some(6.0),
            Model {
                name: "three".into(),
            },
        ),
        (
            None,
            Model {
                name: "four".into(),
            },
        ),
    ])
    .await
    .unwrap();
    let items = log.range_typed::<Model>(LogRange::new()).await.unwrap();
    assert_eq!(items.len(), 4);
    assert_eq!(items[0].data.name, "two");
    assert!(items.iter().any(|item| item.data.name == "four"));
}

#[tokio::test]
async fn cursor_typed_and_parse_errors() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let log = db.log("cursor").unwrap();
    let mut cursor = log.live(Duration::from_millis(1));
    cursor.cancel();
    assert!(cursor.next_raw().await.unwrap().is_none());
    assert!(cursor.next().await.unwrap().is_none());
    assert!(cursor.next_typed::<String>().await.unwrap().is_none());
    assert!(cursor.token().is_cancelled());

    let log = db.log("parse").unwrap();
    log.append_raw("not json".into(), Some(now().unwrap() + 5.0))
        .await
        .unwrap();
    let mut cursor = log.live(Duration::from_millis(1));
    assert!(matches!(cursor.next().await, Err(Error::Json(_))));
    cursor.cancel();
}

#[tokio::test]
async fn range_limit_and_offset_reject_unrepresentable_values() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let log = db.log("bounds").unwrap();
    assert!(matches!(
        log.range(LogRange::new().limit(u64::MAX)).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        log.range(LogRange::new().offset(u64::MAX)).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        log.range(LogRange::new().end(f64::NAN)).await,
        Err(Error::Invalid(_))
    ));
}

#[tokio::test]
async fn load_raw_overwrite_with_no_entries_clears() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let log = db.log("audit").unwrap();
    log.append_at(json!(1), Some(1.0)).await.unwrap();
    log.load_raw(LoadStrategy::Overwrite, Vec::new())
        .await
        .unwrap();
    assert_eq!(log.count().await.unwrap(), 0);
    log.append_at(json!(2), Some(2.0)).await.unwrap();
    log.load_raw(LoadStrategy::Append, Vec::new())
        .await
        .unwrap();
    assert_eq!(log.count().await.unwrap(), 1);
}

#[tokio::test]
async fn nonportable_export_and_names() {
    let db = Database::open(":memory:".into()).await.unwrap();
    assert!(matches!(db.log(""), Err(Error::Invalid(_))));
    assert!(matches!(db.indexed_log("", vec![]), Err(Error::Invalid(_))));
    let log = db.log("audit").unwrap();
    log.append_raw("Infinity".into(), Some(1.0)).await.unwrap();
    assert!(matches!(
        log.dump(Format::Json, Vec::new()).await,
        Err(Error::Json(_))
    ));
    log.clear().await.unwrap();
    assert_eq!(log.name(), "audit");
    assert!(log.indexed().is_empty());
}

#[tokio::test]
async fn stored_nonfinite_timestamp_blocks_batches_and_dumps() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nonfinite.db");
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let log = db.log("audit").unwrap();
    {
        let sqlite = Connection::open(&path).unwrap();
        sqlite
            .execute(
                "INSERT INTO __beaver_logs__ VALUES ('audit', 9e999, '1')",
                [],
            )
            .unwrap();
    }
    assert!(matches!(
        log.append_batch_raw(vec![(Some(1.0), "1".into())]).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        log.dump(Format::Json, Vec::new()).await,
        Err(Error::Invalid(_))
    ));
}

#[tokio::test]
async fn live_none_boundary_and_zero_interval_make_progress() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let log = db.log("live").unwrap();
    let producer = log.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        producer
            .append_at(json!("late"), Some(now().unwrap() + 10.0))
            .await
            .unwrap();
    });
    let stop = CancelToken::new();
    let item = log
        .next_live(None, Duration::ZERO, &stop)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(item.1.data, "\"late\"");
}

#[tokio::test]
async fn cursor_typed_some_value_and_negative_large_collision() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let log = db.log("cursor").unwrap();
    log.append_at(json!({"n": 1}), Some(now().unwrap() + 10.0))
        .await
        .unwrap();
    let mut cursor = log.live(Duration::from_millis(1));
    let item = cursor.next_typed::<Value>().await.unwrap().unwrap();
    assert_eq!(item.data, json!({"n": 1}));
    cursor.cancel();

    let negative = db.log("negative").unwrap();
    negative.append_at(json!(1), Some(-1e300)).await.unwrap();
    negative.append_at(json!(2), Some(-1e300)).await.unwrap();
    let items = negative.range(LogRange::new()).await.unwrap();
    assert_eq!(items.len(), 2);
    assert!(items[1].timestamp > items[0].timestamp);
}

#[tokio::test]
async fn reindex_accepts_an_explicit_subset() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let log = db.indexed_log("audit", vec!["actor".into()]).unwrap();
    log.append_at(json!({"actor": "a"}), Some(1.0))
        .await
        .unwrap();
    assert_eq!(log.reindex(Some(vec!["actor".into()])).await.unwrap(), 1);
    assert!(log.indexes().await.unwrap()[0].complete);
}
