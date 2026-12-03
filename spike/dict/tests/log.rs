use beaver_dict::{
    CancelToken, Database, Error, Filter, Format, LoadStrategy, LogRange, Operator, Order,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    io::Cursor,
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::tempdir;

async fn open(path: &std::path::Path) -> Database {
    Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap()
}

fn raw(path: &std::path::Path) -> Connection {
    let connection = Connection::open(path).unwrap();
    connection.busy_timeout(Duration::from_secs(10)).unwrap();
    connection
}

fn filter(path: &str, operator: Operator, value: Value) -> Filter {
    Filter {
        path: path.into(),
        operator,
        value,
    }
}

fn live_value(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap()
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

#[tokio::test]
async fn append_range_order_collisions_and_raw_payloads() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let log = db.log("audit").unwrap();
    log.append_at(json!("one"), Some(10.0)).await.unwrap();
    log.append_at(json!("two"), Some(10.0)).await.unwrap();
    log.append_at(json!("backdated"), Some(5.0)).await.unwrap();
    let raw = "{\"b\": 1.0000, \"a\": [true, null, \"x\"]}";
    log.append_raw(raw.into(), Some(7.5)).await.unwrap();

    assert_eq!(log.count().await.unwrap(), 4);
    let all = log.range(LogRange::new()).await.unwrap();
    assert_eq!(
        all.iter().map(|item| item.timestamp).collect::<Vec<_>>(),
        [5.0, 7.5, 10.0, 10.000001]
    );
    assert_eq!(all[0].data, json!("backdated"));
    assert_eq!(log.range_raw(LogRange::new()).await.unwrap()[1].data, raw);

    let inclusive = log
        .range(LogRange::new().start(5.0).end(10.0))
        .await
        .unwrap();
    assert_eq!(inclusive.len(), 3);
    let newest = log
        .range(LogRange::new().order(Order::Desc).limit(2))
        .await
        .unwrap();
    assert_eq!(newest[0].data, json!("two"));
    assert_eq!(newest[0].timestamp, 10.000001);
    let page = log.range(LogRange::new().offset(1).limit(1)).await.unwrap();
    assert_eq!(page[0].timestamp, 7.5);
    assert_eq!(log.range(LogRange::new().offset(2)).await.unwrap().len(), 2);

    let before = now();
    log.append_at(json!("clock"), Some(0.0)).await.unwrap();
    let clock = log
        .range(LogRange::new().order(Order::Desc).limit(1))
        .await
        .unwrap();
    assert!(clock[0].timestamp >= before);

    let large = 1e300;
    log.append_at(json!("large-1"), Some(large)).await.unwrap();
    log.append_at(json!("large-2"), Some(large)).await.unwrap();
    let items = log.range(LogRange::new().start(large)).await.unwrap();
    assert_eq!(items.len(), 2);
    assert!(items[1].timestamp > items[0].timestamp);
    assert!(items[1].timestamp.is_finite());

    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(matches!(
            log.append_at(json!(1), Some(bad)).await,
            Err(Error::Invalid(_))
        ));
    }
    assert!(matches!(
        log.range(LogRange::new().start(f64::NAN)).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        Order::parse("ASC; DROP TABLE"),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(db.log(""), Err(Error::Invalid(_))));
}

#[tokio::test]
async fn schema_preserves_released_rows_and_shared_side_tables() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("shared.db");
    let db = open(&path).await;
    db.log("audit").unwrap().append(json!(1)).await.unwrap();
    drop(db);

    let sqlite = raw(&path);
    assert_eq!(
        sqlite
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    sqlite
        .execute_batch(
            "INSERT INTO __beaver_logs__ VALUES ('outside', 42.5, '{\"actor\":\"raw\"}');
             INSERT INTO __beaver_field_index_manifest__ VALUES ('log','outside','actor',1);
             INSERT INTO __beaver_field_index__ VALUES ('log','outside','42.5','actor','stale',NULL);
             INSERT INTO __beaver_field_index__ VALUES ('log','outside','42.5',char(0)||'row',NULL,NULL);",
        )
        .unwrap();
    drop(sqlite);

    let db = open(&path).await;
    let outside = db.indexed_log("outside", vec!["actor".into()]).unwrap();
    let rows = outside.range(LogRange::new()).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].data, json!({"actor": "raw"}));
    let indexes = outside.indexes().await.unwrap();
    assert_eq!(indexes.len(), 1);
    assert_eq!(indexes[0].field, "actor");
    // A legacy writer can leave the marker count unchanged while editing the payload.
    assert!(!indexes[0].complete);
    let predicate = filter("actor", Operator::Eq, json!("raw"));
    assert_eq!(
        outside
            .explain(std::slice::from_ref(&predicate))
            .await
            .unwrap()
            .scanned,
        ["actor"]
    );
    assert_eq!(indexes[0].rows, 1);
    let filtered = outside
        .range(LogRange::new().filter(filter("actor", Operator::Eq, json!("raw"))))
        .await
        .unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(outside.reindex(None).await.unwrap(), 1);
    assert!(outside.indexes().await.unwrap()[0].complete);
    assert_eq!(
        outside.explain(&[predicate]).await.unwrap().indexed,
        ["actor"]
    );
    outside
        .append_at(json!({"actor": "new"}), Some(43.0))
        .await
        .unwrap();
    drop(db);

    let sqlite = raw(&path);
    let (count, index_rows): (i64, i64) = sqlite
        .query_row(
            "SELECT (SELECT count(*) FROM __beaver_logs__ WHERE log_name='outside'),
                    (SELECT count(*) FROM __beaver_field_index__ WHERE name='outside' AND field='actor')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((count, index_rows), (2, 2));
    let integrity: String = sqlite
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}

#[tokio::test]
async fn batches_are_atomic_monotonic_and_indexed() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let log = db.indexed_log("audit", vec!["actor".into()]).unwrap();
    let entries = (0..500)
        .map(|n| (None, json!({"actor": format!("a{n}")})))
        .collect();
    log.append_batch(entries).await.unwrap();
    assert_eq!(log.count().await.unwrap(), 500);
    let items = log.range(LogRange::new()).await.unwrap();
    let timestamps: Vec<f64> = items.iter().map(|item| item.timestamp).collect();
    assert!(timestamps.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(
        log.indexes().await.unwrap()[0].rows,
        500,
        "declared fields are maintained by every write"
    );

    let dense = db.indexed_log("dense", vec!["actor".into()]).unwrap();
    let explicit = vec![
        (Some(100.0), json!({"actor": "first"})),
        (Some(100.0), json!({"actor": "second"})),
        (Some(50.0), json!({"actor": "third"})),
    ];
    dense.append_batch(explicit).await.unwrap();
    let tail = dense.range(LogRange::new().start(100.0)).await.unwrap();
    assert_eq!(tail.len(), 3);
    assert_eq!(
        tail.iter()
            .map(|item| item.data["actor"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["first", "second", "third"]
    );
    assert!(
        tail.windows(2)
            .all(|pair| pair[0].timestamp < pair[1].timestamp)
    );
}

#[tokio::test]
async fn failed_batch_rolls_back_rows_and_index() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("batch.db");
    let db = open(&path).await;
    let log = db.indexed_log("audit", vec!["actor".into()]).unwrap();
    {
        let sqlite = raw(&path);
        sqlite
            .execute_batch(
                "CREATE TRIGGER reject_boom BEFORE INSERT ON __beaver_logs__
                 WHEN NEW.data = '{\"actor\":\"boom\"}'
                 BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            )
            .unwrap();
    }
    let entries = vec![
        (None, json!({"actor": "a"})),
        (None, json!({"actor": "boom"})),
        (None, json!({"actor": "c"})),
    ];
    assert!(log.append_batch(entries).await.is_err());
    assert_eq!(log.count().await.unwrap(), 0);
    assert_eq!(log.indexes().await.unwrap()[0].rows, 0);

    let mut large = vec![(None, json!({"actor": "large"})); 1000];
    large[999] = (None, json!({"actor": "boom"}));
    assert!(log.append_batch(large).await.is_err());
    assert_eq!(log.count().await.unwrap(), 0);
}

#[tokio::test]
async fn filters_agree_between_scan_index_and_mixed_types() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("filters.db");
    let db = open(&path).await;
    let fields = vec![
        "actor".into(),
        "duration".into(),
        "ok".into(),
        "inner.name".into(),
    ];
    let log = db.indexed_log("audit", fields).unwrap();
    for (timestamp, data) in [
        (
            1.0,
            json!({"actor":"reader","duration":900,"ok":true,"inner":{"name":"deep"}}),
        ),
        (2.0, json!({"actor":"reader","duration":2000,"ok":false})),
        (
            3.0,
            json!({"actor":"writer","duration":50,"ok":true,"inner":null}),
        ),
        (4.0, json!({"actor":null,"duration":10,"ok":true})),
        (5.0, json!({"duration":"900","ok":true})),
    ] {
        log.append_at(data, Some(timestamp)).await.unwrap();
    }

    let queries = vec![
        vec![filter("actor", Operator::Eq, json!("reader"))],
        vec![filter("actor", Operator::Ne, json!("reader"))],
        vec![filter("duration", Operator::Gt, json!(1000))],
        vec![filter("duration", Operator::Le, json!(900))],
        vec![filter("duration", Operator::Gt, json!("100"))],
        vec![filter("duration", Operator::Lt, json!("100"))],
        vec![filter("ok", Operator::Eq, json!(true))],
        vec![filter("ok", Operator::Ne, json!(true))],
        vec![filter("inner.name", Operator::Eq, json!("deep"))],
        vec![filter("actor", Operator::Eq, Value::Null)],
        vec![filter("missing", Operator::Eq, json!(1))],
        vec![
            filter("actor", Operator::Eq, json!("reader")),
            filter("duration", Operator::Gt, json!(1000)),
        ],
    ];

    let mut scanned = Vec::new();
    for filters in &queries {
        let mut range = LogRange::new();
        for item in filters {
            range = range.filter(item.clone());
        }
        scanned.push(
            log.range(range)
                .await
                .unwrap()
                .into_iter()
                .map(|item| item.timestamp)
                .collect::<Vec<_>>(),
        );
    }

    let written = log.reindex(None).await.unwrap();
    assert_eq!(written, 5);
    for index in log.indexes().await.unwrap() {
        assert!(index.complete, "{} should be complete", index.field);
    }

    for (filters, expected) in queries.iter().zip(&scanned) {
        let mut range = LogRange::new();
        for item in filters {
            range = range.filter(item.clone());
        }
        let rows = log.range(range).await.unwrap();
        assert_eq!(
            rows.iter().map(|item| item.timestamp).collect::<Vec<_>>(),
            *expected,
            "filters {filters:?}"
        );
    }

    let plan = log
        .explain(&[
            filter("actor", Operator::Eq, json!("reader")),
            filter("missing", Operator::Gt, json!(1)),
        ])
        .await
        .unwrap();
    assert_eq!(plan.indexed, ["actor"]);
    assert_eq!(plan.scanned, ["missing"]);
    assert_eq!(plan.estimated_rows, 5);

    let incomplete = db.indexed_log("incomplete", vec!["actor".into()]).unwrap();
    incomplete
        .append_at(json!({"actor":"x"}), Some(1.0))
        .await
        .unwrap();
    {
        let sqlite = raw(&path);
        sqlite
            .execute(
                "DELETE FROM __beaver_field_index__ WHERE name='incomplete'",
                [],
            )
            .unwrap();
    }
    let rows = incomplete
        .range(LogRange::new().filter(filter("actor", Operator::Eq, json!("x"))))
        .await
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "an incomplete index must fall back to a scan"
    );
}

#[tokio::test]
async fn writes_by_another_handle_keep_a_complete_index_fresh() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let indexed = db.indexed_log("audit", vec!["actor".into()]).unwrap();
    indexed
        .append_at(json!({"actor": "reader"}), Some(1.0))
        .await
        .unwrap();
    indexed.reindex(None).await.unwrap();
    assert!(indexed.indexes().await.unwrap()[0].complete);

    let plain = db.log("audit").unwrap();
    plain
        .append_at(json!({"actor": "writer"}), Some(2.0))
        .await
        .unwrap();
    let rows = indexed
        .range(LogRange::new().filter(filter("actor", Operator::Eq, json!("writer"))))
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(indexed.indexes().await.unwrap()[0].rows, 2);

    let cursor = indexed.live(Duration::from_millis(5));
    cursor.cancel();
}

/// A writer that knows nothing about the field index (a released 2.5 process)
/// appends after the index was marked complete. The index cannot prove the new
/// row was projected, so no filtered read may hide it, warm or reopened.
#[tokio::test]
async fn stale_index_from_a_foreign_writer_never_hides_rows() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("foreign.db");
    let db = open(&path).await;
    let log = db.indexed_log("events", vec!["kind".into()]).unwrap();
    log.append_at(json!({"kind": "match", "id": 1}), Some(1.25))
        .await
        .unwrap();
    assert_eq!(log.reindex(None).await.unwrap(), 1);
    assert_eq!(
        log.explain(&[filter("kind", Operator::Eq, json!("match"))])
            .await
            .unwrap()
            .indexed,
        ["kind"]
    );

    {
        let sqlite = raw(&path);
        sqlite
            .execute(
                "INSERT INTO __beaver_logs__ VALUES
                 ('events', 2.25, '{\"kind\":\"match\",\"id\":2}')",
                [],
            )
            .unwrap();
    }

    let query = || LogRange::new().filter(filter("kind", Operator::Eq, json!("match")));
    let ids = |rows: Vec<beaver_dict::LogItem>| {
        rows.iter()
            .map(|row| row.data["id"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(log.range(query()).await.unwrap()), [1, 2]);
    let plan = log
        .explain(&[filter("kind", Operator::Eq, json!("match"))])
        .await
        .unwrap();
    assert!(
        plan.indexed.is_empty() && plan.scanned == ["kind"],
        "a stale index must be reported as a scan: {plan:?}"
    );

    let key = ("log".into(), "events".into());
    let report = db.indexes().await.unwrap();
    assert_eq!(report[&key], log.indexes().await.unwrap());
    assert!(!report[&key][0].complete);

    let session = db.session(Some(true)).await.unwrap();
    let pending = session.indexed_log("pending", vec!["kind".into()]).unwrap();
    pending.append(json!({"kind": "fixture"})).await.unwrap();
    assert_eq!(session.indexes().await.unwrap().len(), 2);
    session.finish(false).await.unwrap();
    assert_eq!(db.indexes().await.unwrap(), report);

    let reopened = open(&path).await;
    let cold = reopened.indexed_log("events", vec!["kind".into()]).unwrap();
    assert_eq!(ids(cold.range(query()).await.unwrap()), [1, 2]);

    let foreign = ("future-kind".into(), "fixture".into());
    let sqlite = raw(&path);
    sqlite
        .execute(
            "INSERT INTO __beaver_field_index_manifest__ VALUES ('future-kind','fixture','kind',1)",
            [],
        )
        .unwrap();
    let reports = db.indexes().await.unwrap();
    assert!(reports[&foreign][0].complete);
    assert_eq!(reports[&foreign][0].rows, 0);

    sqlite
        .execute_batch("DROP TABLE __beaver_field_index_manifest__")
        .unwrap();
    assert!(db.indexes().await.unwrap().is_empty());
}

/// The harder case: the index was already stale before this engine opened the
/// file, so no marker of ours exists and the manifest says complete. A released
/// 2.5 file stores no per-row proof, so the read must scan rather than trust it.
#[tokio::test]
async fn an_already_stale_released_index_is_not_trusted() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("preexisting.db");
    drop(open(&path).await);
    {
        let sqlite = raw(&path);
        sqlite
            .execute_batch(
                "INSERT INTO __beaver_logs__ VALUES
                   ('events', 1.25, '{\"kind\":\"match\",\"id\":1}'),
                   ('events', 2.25, '{\"kind\":\"match\",\"id\":2}');
                 INSERT INTO __beaver_field_index_manifest__ VALUES ('log','events','kind',1);
                 INSERT INTO __beaver_field_index__ VALUES
                   ('log','events','1.25','kind','match',NULL);",
            )
            .unwrap();
    }

    let db = open(&path).await;
    let log = db.indexed_log("events", vec!["kind".into()]).unwrap();
    let query = || LogRange::new().filter(filter("kind", Operator::Eq, json!("match")));
    let ids = |rows: Vec<beaver_dict::LogItem>| {
        rows.iter()
            .map(|row| row.data["id"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(log.range(query()).await.unwrap()), [1, 2]);
    let plan = log
        .explain(&[filter("kind", Operator::Eq, json!("match"))])
        .await
        .unwrap();
    assert!(plan.indexed.is_empty(), "{plan:?}");
    assert_eq!(plan.scanned, ["kind"]);
    assert!(!log.indexes().await.unwrap()[0].complete);

    assert_eq!(log.reindex(None).await.unwrap(), 2);
    assert_eq!(ids(log.range(query()).await.unwrap()), [1, 2]);
    assert_eq!(
        log.explain(&[filter("kind", Operator::Eq, json!("match"))])
            .await
            .unwrap()
            .indexed,
        ["kind"],
        "reindex rebuilds the released index with coverage markers"
    );
}

#[tokio::test]
async fn reindex_failure_and_clear_keep_flags_honest() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("reindex.db");
    let db = open(&path).await;
    let log = db.indexed_log("audit", vec!["actor".into()]).unwrap();
    log.append_at(json!({"actor": "good"}), Some(1.0))
        .await
        .unwrap();
    {
        let sqlite = raw(&path);
        sqlite
            .execute(
                "INSERT INTO __beaver_logs__ VALUES ('audit', 2.0, '{\"actor\":[1,2]}')",
                [],
            )
            .unwrap();
    }
    assert!(matches!(
        log.reindex(None).await,
        Err(Error::UnindexableField { .. })
    ));
    let indexes = log.indexes().await.unwrap();
    assert!(!indexes[0].complete);
    assert_eq!(
        indexes[0].rows, 1,
        "the indexed append remains; the failed reindex adds nothing"
    );

    log.clear().await.unwrap();
    assert_eq!(log.count().await.unwrap(), 0);
    log.append_at(json!({"actor": "after"}), Some(3.0))
        .await
        .unwrap();
    assert_eq!(log.indexes().await.unwrap()[0].rows, 1);
}

#[tokio::test]
async fn dump_load_json_jsonl_and_atomic_failures() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let source = db.log("source").unwrap();
    for (timestamp, data) in [
        (1.0, json!({"n": 1})),
        (2.0, json!({"n": 2})),
        (3.0, json!({"n": 3})),
    ] {
        source.append_at(data, Some(timestamp)).await.unwrap();
    }

    let json_bytes = source.dump(Format::Json, Vec::new()).await.unwrap();
    let document: Value = serde_json::from_slice(&json_bytes).unwrap();
    assert_eq!(
        document["metadata"],
        json!({"type": "Log", "name": "source", "count": 3})
    );
    assert_eq!(
        document["items"][1],
        json!({"timestamp": 2.0, "data": {"n": 2}})
    );
    let jsonl = source.dump(Format::JsonLines, Vec::new()).await.unwrap();
    assert_eq!(jsonl.iter().filter(|byte| **byte == b'\n').count(), 3);

    let target = db.log("target").unwrap();
    target
        .load(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(json_bytes.clone()),
        )
        .await
        .unwrap();
    assert_eq!(target.count().await.unwrap(), 3);
    assert_eq!(
        target.range(LogRange::new()).await.unwrap()[2].timestamp,
        3.0
    );
    target
        .load(Format::JsonLines, LoadStrategy::Append, Cursor::new(jsonl))
        .await
        .unwrap();
    assert_eq!(target.count().await.unwrap(), 6);

    let collided = db.log("collisions").unwrap();
    collided.append_at(json!(0), Some(2.0)).await.unwrap();
    collided
        .load(
            Format::Json,
            LoadStrategy::Append,
            Cursor::new(json_bytes.clone()),
        )
        .await
        .unwrap();
    assert_eq!(collided.count().await.unwrap(), 4);
    let items = collided.range(LogRange::new().start(2.0)).await.unwrap();
    assert!(
        items
            .windows(2)
            .all(|pair| pair[0].timestamp < pair[1].timestamp)
    );

    let parsed = format!(
        r#"{{"metadata":{{}},"items":[{{"timestamp":10.0,"data":{{"a":1}}}},{{"bad":1}}]}}"#
    );
    assert!(matches!(
        target
            .load(
                Format::Json,
                LoadStrategy::Overwrite,
                Cursor::new(parsed.into_bytes())
            )
            .await,
        Err(Error::Json(_))
    ));
    assert_eq!(target.count().await.unwrap(), 6);
    target
        .load(Format::Json, LoadStrategy::Append, Cursor::new(b"{}"))
        .await
        .unwrap();
    target
        .load(
            Format::JsonLines,
            LoadStrategy::Append,
            Cursor::new(b"\n  \n"),
        )
        .await
        .unwrap();

    let raw_log = db.log("raw").unwrap();
    raw_log
        .load_raw(
            LoadStrategy::Append,
            vec![(Some(5.5), "{\"b\":1,\"a\":2}".into())],
        )
        .await
        .unwrap();
    assert_eq!(
        raw_log.range_raw(LogRange::new()).await.unwrap()[0].data,
        "{\"b\":1,\"a\":2}"
    );

    let dir = tempdir().unwrap();
    let path = dir.path().join("export.db");
    let destination = dir.path().join("dump.json");
    std::fs::write(&destination, "previous").unwrap();
    let db = open(&path).await;
    let log = db.log("export").unwrap();
    log.append_raw("not json".into(), Some(1.0)).await.unwrap();
    assert!(
        log.export_file(Format::Json, destination.clone())
            .await
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "previous");
    log.clear().await.unwrap();
    log.append_at(json!({"ok": true}), Some(2.0)).await.unwrap();
    log.export_file(Format::Json, destination.clone())
        .await
        .unwrap();
    let document: Value = serde_json::from_slice(&std::fs::read(destination).unwrap()).unwrap();
    assert_eq!(
        document["items"],
        json!([{"timestamp": 2.0, "data": {"ok": true}}])
    );
}

#[tokio::test]
async fn live_boundary_cancellation_and_lock_release() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let log = db.log("live").unwrap();
    for (timestamp, data) in [
        (100.0, json!("at-boundary")),
        (100.5, json!("after")),
        (101.0, json!("second")),
    ] {
        log.append_at(data, Some(timestamp)).await.unwrap();
    }
    let stop = CancelToken::new();
    let first = log
        .next_live(Some(100.0), Duration::from_millis(5), &stop)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live_value(&first.1.data), json!("after"));
    let second = log
        .next_live(Some(first.0), Duration::from_millis(5), &stop)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live_value(&second.1.data), json!("second"));

    log.append_at(json!("future"), Some(1000.0)).await.unwrap();
    let future = log
        .next_live(Some(101.0), Duration::from_millis(5), &stop)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live_value(&future.1.data), json!("future"));
    log.append_at(json!("backdated"), Some(500.0))
        .await
        .unwrap();
    log.append_at(json!("next"), Some(1001.0)).await.unwrap();
    let next = log
        .next_live(Some(1000.0), Duration::from_millis(5), &stop)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live_value(&next.1.data), json!("next"));

    let waiting = CancelToken::new();
    let cancel = waiting.clone();
    let waiter = tokio::spawn({
        let log = log.clone();
        async move {
            log.next_live(Some(2000.0), Duration::from_millis(10), &waiting)
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .unwrap()
        .unwrap();
    assert!(result.unwrap().is_none());

    let stop = CancelToken::new();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(30),
            log.next_live(Some(3000.0), Duration::from_millis(10), &stop)
        )
        .await
        .is_err()
    );

    let dir = tempdir().unwrap();
    let path = dir.path().join("lock.db");
    let db = open(&path).await;
    let log = db.log("lock").unwrap();
    let stop = CancelToken::new();
    let wait = tokio::spawn({
        let log = log.clone();
        let stop = stop.clone();
        async move {
            log.next_live(Some(0.0), Duration::from_millis(10), &stop)
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    let wal = tokio::time::timeout(
        Duration::from_secs(2),
        log.append_at(json!({"released": true}), Some(now() + 1.0)),
    )
    .await
    .expect("a waiting live cursor must not hold a SQLite lock");
    wal.unwrap();
    let item = tokio::time::timeout(Duration::from_secs(2), wait)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(live_value(&item.1.data), json!({"released": true}));
}

#[tokio::test]
async fn live_cursor_starts_when_first_polled_and_cancels() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let log = db.log("cursor").unwrap();
    log.append_at(json!("past"), Some(now() - 10.0))
        .await
        .unwrap();
    let mut cursor = log.live(Duration::from_millis(5));
    log.append_at(json!("future"), Some(now() + 10.0))
        .await
        .unwrap();
    let item = tokio::time::timeout(Duration::from_secs(2), cursor.next_raw())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(live_value(&item.data), json!("future"));
    cursor.cancel();
    assert!(cursor.is_cancelled());
}

#[tokio::test]
async fn scoped_transactions_cover_all_modalities_and_rollback() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("mixed.db");
    let db = open(&path).await;
    let log = db.indexed_log("audit", vec!["actor".into()]).unwrap();
    let root = db.transaction().await.unwrap();
    root.dict("d").set("k", json!(1), None).await.unwrap();
    root.list("l").push(json!(1)).await.unwrap();
    root.queue("q").unwrap().put(json!(1), 0.0).await.unwrap();
    root.indexed_log("audit", vec!["actor".into()])
        .unwrap()
        .append_at(json!({"actor": "tx"}), Some(1.0))
        .await
        .unwrap();
    let nested = root.nested().await.unwrap();
    nested
        .log("audit")
        .unwrap()
        .append_at(json!({"actor": "nested"}), Some(2.0))
        .await
        .unwrap();
    nested.finish(true).await.unwrap();
    root.finish(false).await.unwrap();

    assert_eq!(db.dict("d").count().await.unwrap(), 0);
    assert_eq!(db.list("l").count().await.unwrap(), 0);
    assert_eq!(db.queue("q").unwrap().count().await.unwrap(), 0);
    assert_eq!(log.count().await.unwrap(), 0);
    assert_eq!(log.indexes().await.unwrap()[0].rows, 0);

    let root = db.transaction().await.unwrap();
    root.dict("d").set("k", json!(1), None).await.unwrap();
    root.log("audit")
        .unwrap()
        .append_at(json!({"actor": "tx"}), Some(3.0))
        .await
        .unwrap();
    root.finish(true).await.unwrap();
    assert_eq!(db.dict("d").get("k").await.unwrap(), json!(1));
    assert_eq!(log.count().await.unwrap(), 1);

    let root = db.transaction().await.unwrap();
    let scoped = root.indexed_log("audit", vec!["actor".into()]).unwrap();
    assert!(matches!(
        scoped.append_at(json!({"actor": [1, 2]}), Some(4.0)).await,
        Err(Error::UnindexableField { .. })
    ));
    scoped
        .append_at(json!({"actor": "ok"}), Some(4.0))
        .await
        .unwrap();
    root.finish(true).await.unwrap();
    assert_eq!(log.count().await.unwrap(), 2);
    assert_eq!(log.indexes().await.unwrap()[0].rows, 2);
}

#[tokio::test]
#[ignore = "requires REFERENCE_PYTHON with beaver-db==2.5.0"]
async fn installed_25_log_files_and_dumps_both_directions() {
    let python = std::env::var_os("REFERENCE_PYTHON").expect("set REFERENCE_PYTHON");
    let dir = tempdir().unwrap();
    let path = dir.path().join("log.db");
    let dump = dir.path().join("log.json");
    let run = |phase: &str| {
        let output = Command::new(&python)
            .arg("-c")
            .arg(include_str!("log_exchange_25.py"))
            .arg(phase)
            .arg(&path)
            .arg(&dump)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run("write");

    let db = open(&path).await;
    let log = db
        .indexed_log("audit", vec!["actor".into(), "duration".into()])
        .unwrap();
    assert_eq!(log.count().await.unwrap(), 3);
    let rows = log
        .range(LogRange::new().filter(filter("actor", Operator::Eq, json!("reader"))))
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    let plan = log
        .explain(&[filter("actor", Operator::Eq, json!("reader"))])
        .await
        .unwrap();
    assert_eq!(
        plan.scanned,
        ["actor"],
        "a released index carries no per-row proof, so it scans"
    );
    assert!(plan.indexed.is_empty());
    assert_eq!(plan.estimated_rows, 3);

    log.append_at(
        json!({"actor": "rust", "duration": 7, "note": "from rust"}),
        Some(1000.25),
    )
    .await
    .unwrap();
    log.reindex(None).await.unwrap();
    let plan = log
        .explain(&[filter("actor", Operator::Eq, json!("reader"))])
        .await
        .unwrap();
    assert_eq!(
        plan.indexed,
        ["actor"],
        "reindex rebuilds the released index with coverage markers"
    );
    let json_bytes = log.dump(Format::Json, Vec::new()).await.unwrap();
    let jsonl_bytes = log.dump(Format::JsonLines, Vec::new()).await.unwrap();
    std::fs::write(dump.with_extension("rust.json"), &json_bytes).unwrap();
    std::fs::write(dump.with_extension("rust.jsonl"), &jsonl_bytes).unwrap();
    drop(log);
    drop(db);

    run("read");
}

#[tokio::test]
#[ignore = "requires REFERENCE_PYTHON with beaver-db==2.5.0"]
async fn installed_25_writer_cannot_hide_rows_from_a_rust_index() {
    // The coordinator's compatibility case: a Rust process indexes a log, then
    // a released 2.5 process appends through a handle that declares no index.
    let python = std::env::var_os("REFERENCE_PYTHON").expect("set REFERENCE_PYTHON");
    let dir = tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let db = open(&path).await;
    let log = db.indexed_log("events", vec!["kind".into()]).unwrap();
    log.append_at(json!({"kind": "match", "id": 1}), Some(1.25))
        .await
        .unwrap();
    assert_eq!(log.reindex(None).await.unwrap(), 1);
    assert_eq!(
        log.explain(&[filter("kind", Operator::Eq, json!("match"))])
            .await
            .unwrap()
            .indexed,
        ["kind"]
    );

    let status = Command::new(&python)
        .arg("-I")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/log_legacy_writer.py"
        ))
        .arg("--append")
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success(), "the 2.5 writer failed");

    let query = || LogRange::new().filter(filter("kind", Operator::Eq, json!("match")));
    let ids = |rows: Vec<beaver_dict::LogItem>| {
        rows.iter()
            .map(|row| row.data["id"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(log.range(query()).await.unwrap()), [1, 2]);
    drop(db);

    let reopened = open(&path).await;
    let cold = reopened.indexed_log("events", vec!["kind".into()]).unwrap();
    assert_eq!(ids(cold.range(query()).await.unwrap()), [1, 2]);
}

#[tokio::test]
async fn unrelated_sql_failure_does_not_spin() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("failure.db");
    let db = open(&path).await;
    let log = db.log("audit").unwrap();
    {
        let sqlite = raw(&path);
        sqlite
            .execute_batch(
                "CREATE TRIGGER reject_all BEFORE INSERT ON __beaver_logs__
                 BEGIN SELECT RAISE(ABORT, 'nope'); END;",
            )
            .unwrap();
    }
    let start = std::time::Instant::now();
    assert!(log.append_at(json!(1), Some(1.0)).await.is_err());
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(log.count().await.unwrap(), 0);
}

#[tokio::test]
async fn concurrent_in_process_writers_share_one_file() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("writers.db");
    let db = std::sync::Arc::new(open(&path).await);
    let mut tasks = Vec::new();
    for writer in 0..8 {
        let db = db.clone();
        tasks.push(tokio::spawn(async move {
            let log = db.log("shared").unwrap();
            for n in 0..25 {
                log.append_at(json!({"writer": writer, "n": n}), Some(2000.0))
                    .await
                    .unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let log = db.log("shared").unwrap();
    assert_eq!(log.count().await.unwrap(), 200);
    let items = log.range(LogRange::new()).await.unwrap();
    assert!(
        items
            .windows(2)
            .all(|pair| pair[0].timestamp < pair[1].timestamp)
    );
    let unique = items
        .iter()
        .map(|item| item.data["writer"].as_u64().unwrap() * 1000 + item.data["n"].as_u64().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(unique.len(), 200);
}

#[tokio::test]
async fn missing_log_tables_are_repaired_on_open() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("repair.db");
    {
        let db = open(&path).await;
        db.log("audit")
            .unwrap()
            .append_at(json!({"kept": true}), Some(1.0))
            .await
            .unwrap();
    }
    {
        let sqlite = raw(&path);
        sqlite
            .execute_batch(
                "DROP TABLE __beaver_logs__;
                 DROP TABLE __beaver_field_index__;
                 DROP TABLE __beaver_field_index_manifest__;",
            )
            .unwrap();
    }
    let db = open(&path).await;
    let log = db.indexed_log("audit", vec!["actor".into()]).unwrap();
    assert_eq!(log.count().await.unwrap(), 0);
    log.append_at(json!({"actor": "repaired"}), Some(2.0))
        .await
        .unwrap();
    assert_eq!(log.count().await.unwrap(), 1);
    assert_eq!(log.indexes().await.unwrap()[0].rows, 1);
}

#[tokio::test]
async fn reindexing_one_field_preserves_queries_on_the_other_field() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("events.db")).await;
    let log = db
        .indexed_log("events", vec!["kind".into(), "state".into()])
        .unwrap();
    log.append_at(json!({"kind": "test", "state": "ready"}), Some(1.25))
        .await
        .unwrap();
    log.reindex(None).await.unwrap();
    let ready = LogRange::default().filter(filter("state", Operator::Eq, json!("ready")));
    assert_eq!(log.range(ready.clone()).await.unwrap().len(), 1);
    log.reindex(Some(vec!["kind".into()])).await.unwrap();
    assert_eq!(
        log.range(ready.clone()).await.unwrap().len(),
        1,
        "selective reindex hid a committed log row"
    );
    assert_eq!(
        log.explain(&[filter("state", Operator::Eq, json!("ready"))])
            .await
            .unwrap()
            .indexed,
        ["state"],
        "the untouched field keeps its complete projection"
    );
    let indexes = log.indexes().await.unwrap();
    assert_eq!(
        indexes
            .iter()
            .find(|index| index.field == "state")
            .unwrap()
            .rows,
        1,
        "selective reindex must not delete the other field's rows"
    );
}

/// The harder case for a partial repair: a released 2.5 file that was already
/// stale before this engine opened it, with several declared fields. Rebuilding
/// one field must answer correctly, must not mint per-row coverage the file
/// never had, and must still scan the fields it did not touch.
#[tokio::test]
async fn selective_reindex_of_a_stale_released_file_keeps_scanning_until_a_full_rebuild() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("stale-multi.db");
    drop(open(&path).await);
    {
        let sqlite = raw(&path);
        sqlite
            .execute_batch(
                "INSERT INTO __beaver_logs__ VALUES
                   ('events', 1.25, '{\"kind\":\"match\",\"state\":\"ready\",\"id\":1}'),
                   ('events', 2.25, '{\"kind\":\"other\",\"id\":2}');
                 INSERT INTO __beaver_field_index_manifest__ VALUES
                   ('log','events','kind',1), ('log','events','state',1);
                 INSERT INTO __beaver_field_index__ VALUES
                   ('log','events','1.25','kind','match',NULL),
                   ('log','events','1.25','state','ready',NULL),
                   ('log','events','2.25','kind','other',NULL);",
            )
            .unwrap();
    }
    let db = open(&path).await;
    let log = db
        .indexed_log("events", vec!["kind".into(), "state".into()])
        .unwrap();
    let timestamps = |rows: Vec<beaver_dict::LogItem>| {
        rows.into_iter()
            .map(|row| row.timestamp)
            .collect::<Vec<_>>()
    };
    let query =
        |field: &str, value: Value| LogRange::new().filter(filter(field, Operator::Eq, value));

    // While stale, both fields answer from the stored rows.
    assert_eq!(
        timestamps(log.range(query("state", json!("ready"))).await.unwrap()),
        [1.25]
    );
    assert_eq!(
        timestamps(log.range(query("kind", json!("other"))).await.unwrap()),
        [2.25]
    );

    assert_eq!(
        log.reindex(Some(vec!["state".into()])).await.unwrap(),
        2,
        "a selective repair still visits every row"
    );
    let plan = log
        .explain(&[filter("state", Operator::Eq, json!("ready"))])
        .await
        .unwrap();
    assert!(
        plan.indexed.is_empty() && plan.scanned == ["state"],
        "a partial repair must not mint coverage for legacy rows: {plan:?}"
    );
    assert!(
        log.indexes()
            .await
            .unwrap()
            .iter()
            .all(|index| !index.complete),
        "2.5 rows stay unproven after a partial repair"
    );
    assert_eq!(
        timestamps(log.range(query("state", json!("ready"))).await.unwrap()),
        [1.25]
    );
    assert_eq!(
        timestamps(log.range(query("kind", json!("other"))).await.unwrap()),
        [2.25]
    );
    assert_eq!(
        timestamps(log.range(query("state", json!("missing"))).await.unwrap()),
        Vec::<f64>::new(),
        "a field absent from a stored row never matches"
    );
    drop(log);
    drop(db);

    // A reopen sees the same conservative state and the same answers.
    let db = open(&path).await;
    let log = db
        .indexed_log("events", vec!["kind".into(), "state".into()])
        .unwrap();
    assert_eq!(
        timestamps(log.range(query("state", json!("ready"))).await.unwrap()),
        [1.25]
    );
    assert_eq!(
        timestamps(log.range(query("kind", json!("other"))).await.unwrap()),
        [2.25]
    );
    assert!(
        log.explain(&[filter("state", Operator::Eq, json!("ready"))])
            .await
            .unwrap()
            .indexed
            .is_empty()
    );

    // Only the full rebuild proves coverage, and then every field agrees with
    // the full scan, including the absent one.
    assert_eq!(log.reindex(None).await.unwrap(), 2);
    assert_eq!(
        log.explain(&[
            filter("state", Operator::Eq, json!("ready")),
            filter("kind", Operator::Eq, json!("other")),
        ])
        .await
        .unwrap()
        .indexed,
        ["state", "kind"]
    );
    assert_eq!(
        timestamps(log.range(query("state", json!("ready"))).await.unwrap()),
        [1.25]
    );
    assert_eq!(
        timestamps(log.range(query("kind", json!("other"))).await.unwrap()),
        [2.25]
    );
    assert_eq!(
        timestamps(log.range(query("state", json!("missing"))).await.unwrap()),
        Vec::<f64>::new()
    );
    let indexes = log.indexes().await.unwrap();
    assert!(indexes.iter().all(|index| index.complete));
    let counts: Vec<_> = indexes.iter().map(|i| (i.field.as_str(), i.rows)).collect();
    assert_eq!(counts, [("kind", 2), ("state", 1)]);
}

/// The released writer keys index rows with Python's float repr, so timestamp
/// 1.0 is stored as "1.0", while this engine writes "1". A repair of that row
/// must remove both spellings: leaving the old projection behind would make the
/// stale value answer a filtered read once coverage markers make the index look
/// fresh.
#[tokio::test]
async fn repairing_a_python_keyed_row_drops_the_conflicting_float_alias() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("alias.db");
    drop(open(&path).await);
    {
        let sqlite = raw(&path);
        sqlite
            .execute_batch(
                "INSERT INTO __beaver_logs__ VALUES
                   ('events', 1.0, '{\"kind\":\"match\",\"state\":\"ready\",\"id\":1}');
                 INSERT INTO __beaver_field_index_manifest__ VALUES
                   ('log','events','kind',1), ('log','events','state',1);
                 INSERT INTO __beaver_field_index__ VALUES
                   ('log','events','1.0','kind','legacy',NULL),
                   ('log','events','1.0','state','stale',NULL);",
            )
            .unwrap();
    }
    let db = open(&path).await;
    let log = db
        .indexed_log("events", vec!["kind".into(), "state".into()])
        .unwrap();
    let query =
        |field: &str, value: Value| LogRange::new().filter(filter(field, Operator::Eq, value));
    let count = |rows: Vec<beaver_dict::LogItem>| rows.len();
    let keys = |sqlite: &Connection, field: &str| {
        let mut statement = sqlite
            .prepare("SELECT item_key FROM __beaver_field_index__ WHERE field=? ORDER BY item_key")
            .unwrap();
        statement
            .query_map([field], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };

    // While stale, the stored row wins over both released projections.
    assert_eq!(
        count(log.range(query("kind", json!("legacy"))).await.unwrap()),
        0
    );
    assert_eq!(
        count(log.range(query("kind", json!("match"))).await.unwrap()),
        1
    );

    assert_eq!(log.reindex(Some(vec!["state".into()])).await.unwrap(), 1);
    {
        let sqlite = raw(&path);
        assert_eq!(
            keys(&sqlite, "state"),
            ["1"],
            "the repair replaces the alias"
        );
        assert_eq!(
            keys(&sqlite, "kind"),
            ["1.0"],
            "the untouched field keeps its released projection"
        );
    }
    assert_eq!(
        count(log.range(query("state", json!("ready"))).await.unwrap()),
        1
    );
    assert_eq!(
        count(log.range(query("state", json!("stale"))).await.unwrap()),
        0
    );

    assert_eq!(log.reindex(None).await.unwrap(), 1);
    // Coverage is now provable, so a surviving alias would answer with the old
    // value and hide the row's real value. Neither filter may do that.
    assert_eq!(
        count(log.range(query("kind", json!("match"))).await.unwrap()),
        1
    );
    assert_eq!(
        count(log.range(query("kind", json!("legacy"))).await.unwrap()),
        0
    );
    assert_eq!(
        count(log.range(query("state", json!("ready"))).await.unwrap()),
        1
    );
    assert_eq!(
        count(log.range(query("state", json!("stale"))).await.unwrap()),
        0
    );
    {
        let sqlite = raw(&path);
        let aliases: i64 = sqlite
            .query_row(
                "SELECT count(*) FROM __beaver_field_index__ WHERE item_key <> '1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(aliases, 0, "no Python-keyed projection survives the repair");
    }
    let indexes = log.indexes().await.unwrap();
    assert!(
        indexes
            .iter()
            .all(|index| index.complete && index.rows == 1),
        "{indexes:?}"
    );

    drop(log);
    drop(db);
    let db = open(&path).await;
    let log = db
        .indexed_log("events", vec!["kind".into(), "state".into()])
        .unwrap();
    assert_eq!(
        count(log.range(query("kind", json!("legacy"))).await.unwrap()),
        0
    );
    assert_eq!(
        count(log.range(query("kind", json!("match"))).await.unwrap()),
        1
    );
}

/// A failed selective reindex must leave the projections it did not target and
/// the completeness flags exactly as they were.
#[tokio::test]
async fn selective_reindex_failure_keeps_the_other_projection_and_flags() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("selective-rollback.db");
    let db = open(&path).await;
    let log = db
        .indexed_log("events", vec!["kind".into(), "state".into()])
        .unwrap();
    log.append_at(json!({"kind": "match", "state": "ready"}), Some(1.0))
        .await
        .unwrap();
    log.append_at(json!({"kind": "other", "state": "done"}), Some(2.0))
        .await
        .unwrap();
    assert_eq!(log.reindex(None).await.unwrap(), 2);
    let snapshot = || {
        let sqlite = raw(&path);
        let rows: Vec<(String, String, String)> = sqlite
            .prepare(
                "SELECT item_key, field, coalesce(value, '<null>')
                   FROM __beaver_field_index__ ORDER BY item_key, field",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let flags: Vec<(String, i64)> = sqlite
            .prepare("SELECT field, complete FROM __beaver_field_index_manifest__ ORDER BY field")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        (rows, flags)
    };
    let before = snapshot();
    {
        let sqlite = raw(&path);
        sqlite
            .execute(
                "INSERT INTO __beaver_logs__ VALUES
                 ('events', 3.0, '{\"kind\":\"broken\",\"state\":[1,2]}')",
                [],
            )
            .unwrap();
    }
    assert!(matches!(
        log.reindex(Some(vec!["state".into()])).await,
        Err(Error::UnindexableField { .. })
    ));
    assert_eq!(
        snapshot(),
        before,
        "a failed selective reindex rolls back rows and flags"
    );
    assert_eq!(
        log.range(LogRange::new().filter(filter("kind", Operator::Eq, json!("match"))))
            .await
            .unwrap()
            .iter()
            .map(|row| row.timestamp)
            .collect::<Vec<_>>(),
        [1.0],
        "the committed rows still answer correctly"
    );
}

/// A field declared after another handle already covered every row needs only
/// its own repair: the existing per-row markers still prove that repair.
#[tokio::test]
async fn selective_reindex_completes_a_new_field_on_a_covered_index() {
    let directory = tempdir().unwrap();
    let db = open(&directory.path().join("covered.db")).await;
    let log = db.indexed_log("events", vec!["kind".into()]).unwrap();
    log.append_at(json!({"kind": "match", "state": "ready"}), Some(1.0))
        .await
        .unwrap();
    log.append_at(json!({"kind": "other"}), Some(2.0))
        .await
        .unwrap();
    assert_eq!(log.reindex(None).await.unwrap(), 2);

    let wider = db
        .indexed_log("events", vec!["kind".into(), "state".into()])
        .unwrap();
    let query =
        |field: &str, value: Value| LogRange::new().filter(filter(field, Operator::Eq, value));
    let timestamps = |rows: Vec<beaver_dict::LogItem>| {
        rows.into_iter()
            .map(|row| row.timestamp)
            .collect::<Vec<_>>()
    };
    assert!(
        !wider
            .indexes()
            .await
            .unwrap()
            .iter()
            .find(|index| index.field == "state")
            .unwrap()
            .complete
    );
    assert_eq!(
        wider
            .explain(&[filter("state", Operator::Eq, json!("ready"))])
            .await
            .unwrap()
            .scanned,
        ["state"]
    );

    assert_eq!(wider.reindex(Some(vec!["state".into()])).await.unwrap(), 2);
    assert_eq!(
        wider
            .explain(&[filter("state", Operator::Eq, json!("ready"))])
            .await
            .unwrap()
            .indexed,
        ["state"]
    );
    assert_eq!(
        timestamps(wider.range(query("state", json!("ready"))).await.unwrap()),
        [1.0]
    );
    assert_eq!(
        timestamps(wider.range(query("kind", json!("other"))).await.unwrap()),
        [2.0]
    );
    assert_eq!(
        timestamps(wider.range(query("state", json!("missing"))).await.unwrap()),
        Vec::<f64>::new()
    );
    let indexes = wider.indexes().await.unwrap();
    assert!(indexes.iter().all(|index| index.complete), "{indexes:?}");
    assert_eq!(
        indexes
            .iter()
            .find(|index| index.field == "state")
            .unwrap()
            .rows,
        1
    );
}

#[tokio::test]
async fn default_reindex_on_a_narrow_handle_preserves_other_declared_fields() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("logs.db");
    let db = open(&path).await;
    let both = db
        .indexed_log("events", vec!["kind".into(), "state".into()])
        .unwrap();
    both.append_at(json!({"kind": "event", "state": "ready"}), Some(1.25))
        .await
        .unwrap();
    assert_eq!(both.reindex(None).await.unwrap(), 1);
    let other = open(&path).await;
    let narrow = other.indexed_log("events", vec!["kind".into()]).unwrap();
    assert_eq!(narrow.reindex(None).await.unwrap(), 1);
    let query = LogRange::new().filter(filter("state", Operator::Eq, json!("ready")));
    assert_eq!(both.range(query.clone()).await.unwrap().len(), 1);
    let reopened = open(&path).await;
    assert_eq!(
        reopened
            .log("events")
            .unwrap()
            .range(query)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_colliding_backdated_append_stays_before_later_entries() {
    let dir = tempdir().unwrap();
    let db = open(&dir.path().join("collisions.db")).await;
    let log = db.log("events").unwrap();
    for (timestamp, value) in [(1.25, "first"), (3.25, "later"), (1.25, "collision")] {
        log.append_at(json!(value), Some(timestamp)).await.unwrap();
    }
    let rows = log.range(LogRange::default()).await.unwrap();
    let actual: Vec<_> = rows
        .into_iter()
        .map(|row| (row.timestamp, row.data))
        .collect();
    assert_eq!(
        actual,
        [
            (1.25, json!("first")),
            (1.25 + 1e-6, json!("collision")),
            (3.25, json!("later"))
        ]
    );
}

#[tokio::test]
async fn collision_seek_returns_the_first_free_step_in_a_dense_log() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let log = db.log("dense").unwrap();
    let start: f64 = 1.25;
    let mut candidate = start;
    for i in 0..200 {
        log.append_at(json!(i), Some(candidate)).await.unwrap();
        candidate += 1e-6;
    }
    let off_grid = candidate - 0.5e-6;
    log.append_at(json!("between"), Some(off_grid))
        .await
        .unwrap();
    log.append_at(json!("collision"), Some(start))
        .await
        .unwrap();
    let rows = log.range(LogRange::new().start(off_grid)).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].timestamp, off_grid);
    assert_eq!(rows[1].data, json!("collision"));
    assert_eq!(rows[1].timestamp, candidate);
}

#[tokio::test]
async fn raw_sql_update_preserves_filtered_visibility_for_open_and_reopened_readers() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("events.db");
    let db = open(&path).await;
    let log = db.indexed_log("events", vec!["kind".into()]).unwrap();
    log.append_at(json!({"kind": "old"}), Some(1.25))
        .await
        .unwrap();
    log.reindex(None).await.unwrap();
    raw(&path)
        .execute(
            "UPDATE __beaver_logs__ SET data=? WHERE log_name=? AND timestamp=?",
            rusqlite::params![r#"{"kind":"new"}"#, "events", 1.25],
        )
        .unwrap();
    let query = LogRange::new().filter(filter("kind", Operator::Eq, json!("new")));
    let reopened = open(&path).await;
    for reader in [log, reopened.log("events").unwrap()] {
        let entries = reader.range(query.clone()).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].data, json!({"kind":"new"}));
    }
}

#[tokio::test]
async fn external_replacement_invalidates_only_the_committed_log() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("replacement.db");
    let db = open(&path).await;
    for name in ["events", "control"] {
        let handle = db.indexed_log(name, vec!["kind".into()]).unwrap();
        handle
            .append_at(json!({"kind":"old"}), Some(1.5))
            .await
            .unwrap();
        handle.reindex(None).await.unwrap();
    }
    let status = Command::new("python3")
        .arg("-I")
        .arg("-c")
        .arg(
            r#"
import sqlite3, sys
with sqlite3.connect(sys.argv[1]) as c:
    c.execute("BEGIN IMMEDIATE")
    c.execute("DELETE FROM __beaver_logs__ WHERE log_name='control'")
    c.rollback()
    c.execute("DELETE FROM __beaver_logs__ WHERE log_name='events'")
    c.execute("INSERT INTO __beaver_logs__ (log_name, timestamp, data) VALUES (?, ?, ?)",
              ('events', 1.5, '{"kind":"new"}'))
"#,
        )
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    let cold = open(&path).await;
    let events = cold.indexed_log("events", vec!["kind".into()]).unwrap();
    let control = cold.log("control").unwrap();
    let old = filter("kind", Operator::Eq, json!("old"));
    let new = filter("kind", Operator::Eq, json!("new"));
    assert_eq!(
        control
            .explain(std::slice::from_ref(&old))
            .await
            .unwrap()
            .indexed,
        ["kind"]
    );
    assert_eq!(
        control
            .range(LogRange::new().filter(old.clone()))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        events
            .range(LogRange::new().filter(old))
            .await
            .unwrap()
            .is_empty()
    );
    let rows = events
        .range(LogRange::new().filter(new.clone()))
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].timestamp, &rows[0].data),
        (1.5, &json!({"kind":"new"}))
    );
    assert_eq!(events.reindex(None).await.unwrap(), 1);
    assert_eq!(events.explain(&[new]).await.unwrap().indexed, ["kind"]);
}

#[tokio::test]
async fn first_projection_failure_keeps_context_and_rolls_back_declaration() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("projection.db");
    let db = open(&path).await;
    let log = db
        .indexed_log("audit", vec!["details.actor".into()])
        .unwrap();
    let error = log
        .append_batch(vec![
            (Some(1.0), json!({"details": {"actor": "ok"}})),
            (Some(2.0), json!({"details": {"actor": []}})),
        ])
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        Error::UnindexableField { kind, name, item_key, field, value_type: "list", .. }
            if kind == "log" && name == "audit" && item_key.parse::<f64>() == Ok(2.0)
                && field == "details.actor"
    ));
    assert_eq!(log.count().await.unwrap(), 0);
    drop(log);
    drop(db);
    let reopened = Database::open_read_only(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    assert!(reopened.indexes().await.unwrap().is_empty());
}
