use beaver_dict::{Database, Error, Format, ListSlice, LoadStrategy, StagedOutput};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    io::{self, BufReader, Cursor, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

#[tokio::test]
async fn ordering_indexing_membership_and_batches() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let list = db.list("Name");
    let other = db.list("name");
    assert_eq!(list.count().await.unwrap(), 0);
    assert_eq!(list.pop().await.unwrap(), None);
    assert_eq!(list.deque().await.unwrap(), None);
    list.batched().commit().await.unwrap();
    let mut abandoned = list.batched();
    abandoned.push(json!("abandoned"));
    drop(abandoned);
    let mut batch = list.batched();
    batch.push(json!(1));
    batch.prepend(json!(2));
    batch.push(json!(1));
    batch.prepend(json!(3));
    batch.commit().await.unwrap();
    assert_eq!(list.iter().await.unwrap().collect::<Vec<_>>(), [3, 2, 1, 1]);
    assert_eq!(other.count().await.unwrap(), 0);
    assert!(list.contains(json!(1)).await.unwrap());
    assert!(!list.contains(json!(true)).await.unwrap());
    assert_eq!(list.get(-4).await.unwrap(), 3);
    assert_eq!(list.get(2).await.unwrap(), 1);
    assert_eq!(
        list.get_slice(ListSlice {
            start: Some(-3),
            stop: Some(-1),
            step: 1
        })
        .await
        .unwrap(),
        [2, 1]
    );
    assert_eq!(
        list.get_slice(ListSlice {
            start: Some(i64::MIN),
            stop: Some(i64::MAX),
            step: 1
        })
        .await
        .unwrap(),
        [3, 2, 1, 1]
    );
    assert!(
        list.get_slice(ListSlice {
            start: Some(3),
            stop: Some(2),
            step: 1
        })
        .await
        .unwrap()
        .is_empty()
    );
    for step in [0, -1, 2] {
        assert!(matches!(
            list.get_slice(ListSlice {
                step,
                ..Default::default()
            })
            .await,
            Err(Error::Invalid(_))
        ));
    }
    for index in [i64::MIN, -5, 4, i64::MAX] {
        assert!(matches!(list.get(index).await, Err(Error::ListIndex(i)) if i == index));
        assert!(matches!(list.set(index, json!(99)).await, Err(Error::ListIndex(i)) if i == index));
        assert!(matches!(list.delete(index).await, Err(Error::ListIndex(i)) if i == index));
    }
    list.set(-1, json!({"a": [1,2], "b": null})).await.unwrap();
    assert!(list.contains(json!({"b": null, "a": [1,2]})).await.unwrap());
    list.delete(-2).await.unwrap();
    list.insert(i64::MIN, json!(null)).await.unwrap();
    list.insert(i64::MAX, json!(4)).await.unwrap();
    list.insert(2, json!("mid")).await.unwrap();
    assert_eq!(list.deque().await.unwrap(), Some(Value::Null));
    assert_eq!(list.pop().await.unwrap(), Some(json!(4)));
    let snapshot = list.iter().await.unwrap();
    list.clear().await.unwrap();
    assert_eq!(
        snapshot.collect::<Vec<_>>(),
        [
            json!(3),
            json!("mid"),
            json!(2),
            json!({"a":[1,2],"b":null})
        ]
    );
    list.prepend(json!(1)).await.unwrap();
    list.push(json!(2)).await.unwrap();
    assert_eq!(list.count().await.unwrap(), 2);
}

#[tokio::test]
async fn fractional_key_regressions_and_contention() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("list.db");
    let db = Database::open(file.to_str().unwrap().into()).await.unwrap();
    let raw = Connection::open(file).unwrap();
    raw.execute_batch(
        "INSERT INTO __beaver_lists__ VALUES ('gap','Vz','1'), ('gap','W1','2'),
        ('tight','V','1'), ('tight','V0','2'), ('invalid','\u{00e9}','3');",
    )
    .unwrap();
    // Exercise adjacent first digits, a long lower suffix, and repeated inserts.
    let list = db.list("gap");
    for number in 0..300 {
        list.insert(1, json!(number)).await.unwrap();
    }
    let items: Vec<_> = list.iter().await.unwrap().collect();
    assert_eq!(items[0], 1);
    assert_eq!(
        items[1..301],
        (0..300).rev().map(|n| json!(n)).collect::<Vec<_>>()
    );
    assert_eq!(items[301], 2);
    let ends = db.list("ends");
    ends.write_batch(
        (0..1000).map(|n| json!(n)).collect(),
        (1..=1000).map(|n| json!(-n)).collect(),
    )
    .await
    .unwrap();
    assert_eq!(
        ends.iter().await.unwrap().collect::<Vec<_>>(),
        (-1000..1000).map(|n| json!(n)).collect::<Vec<_>>()
    );
    // Python 2.5 returns V0V here, which sorts after V0. Rust rejects the gap.
    assert!(matches!(
        db.list("tight").insert(1, json!(0)).await,
        Err(Error::Invalid(_))
    ));
    assert_eq!(db.list("tight").count().await.unwrap(), 2);
    assert!(matches!(
        db.list("invalid").push(json!(0)).await,
        Err(Error::Invalid(_))
    ));
}

#[tokio::test]
async fn dump_load_and_malformed_inputs_are_atomic() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let source = db.list("源\n");
    let data = b"\nnull\n18446744073709551617001\n{\"$serde_json::private::Number\":\"literal\",\"a\":[1.12345678901234567890123e+10,\"caf\\u00e9\"]}\ntrue\ntrue\n";
    source
        .load(
            Format::JsonLines,
            LoadStrategy::Overwrite,
            Cursor::new(data),
        )
        .await
        .unwrap();
    let expected = source.iter().await.unwrap().collect::<Vec<_>>();
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("dump");
    let target = db.list("target");
    for format in [Format::Json, Format::JsonLines] {
        let bytes = source.dump(format, Vec::new()).await.unwrap();
        source.dump_file(format, destination.clone()).await.unwrap();
        if format == Format::Json {
            let doc = beaver_dict::parse_json(std::str::from_utf8(&bytes).unwrap()).unwrap();
            assert_eq!(doc["metadata"]["type"], "List");
            assert_eq!(doc["metadata"]["name"], "源\n");
            assert_eq!(doc["metadata"]["count"], 5);
            assert!(
                doc["metadata"]["dump_date"]
                    .as_str()
                    .unwrap()
                    .ends_with("+00:00")
            );
            assert_eq!(doc["items"], json!(expected));
        } else {
            assert!(
                String::from_utf8(bytes.clone())
                    .unwrap()
                    .contains("18446744073709551617001")
            );
            assert_eq!(std::fs::read(&destination).unwrap(), bytes);
        }
        target.push(json!("stale")).await.unwrap();
        target
            .load(format, LoadStrategy::Overwrite, Cursor::new(bytes.clone()))
            .await
            .unwrap();
        target
            .load(format, LoadStrategy::Append, Cursor::new(bytes))
            .await
            .unwrap();
        assert_eq!(
            target.iter().await.unwrap().collect::<Vec<_>>(),
            [expected.clone(), expected.clone()].concat()
        );
    }

    for (format, bad) in [
        (Format::Json, r#"{"items":[3,]}"#),
        (Format::Json, r#"[1,2]"#),
        (Format::Json, r#"{"metadata":{"count":0}}"#),
        (Format::Json, r#"{"items":[3],"items":[]}"#),
        (Format::Json, r#"{"items":[3]} trailing"#),
        (Format::Json, r#"{"items":null}"#),
        (Format::Json, r#"{"items":[3, {"x":[{"y":0,"y":1}]}]}"#),
        (Format::JsonLines, "3\nNaN\n"),
    ] {
        for strategy in [LoadStrategy::Overwrite, LoadStrategy::Append] {
            assert!(
                target
                    .load(format, strategy, Cursor::new(bad))
                    .await
                    .is_err()
            );
            assert_eq!(target.count().await.unwrap(), 10);
            assert_eq!(target.get(0).await.unwrap(), Value::Null);
        }
    }
    target
        .load(
            Format::Json,
            LoadStrategy::Overwrite,
            Cursor::new(r#"{"items":[]}"#),
        )
        .await
        .unwrap();
    assert_eq!(target.count().await.unwrap(), 0);
    assert_eq!(
        target.dump(Format::JsonLines, Vec::new()).await.unwrap(),
        b""
    );
}

#[tokio::test]
async fn list_and_dictionary_share_nested_transactions_and_savepoints() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mixed.db").to_str().unwrap().to_owned();
    let db = Database::open(file.clone()).await.unwrap();
    let peer = Database::open_with_timeout(file, Duration::from_millis(30))
        .await
        .unwrap();
    db.list("same").push(json!("committed")).await.unwrap();
    let root = db.transaction().await.unwrap();
    let nested = root.nested().await.unwrap();
    let list = nested.list("same");
    list.push(json!("nested")).await.unwrap();
    nested
        .dict("same")
        .set("key", json!(1), None)
        .await
        .unwrap();
    assert!(
        list.load(
            Format::JsonLines,
            LoadStrategy::Overwrite,
            Cursor::new("4\ninvalid")
        )
        .await
        .is_err()
    );
    assert_eq!(list.get(-1).await.unwrap(), "nested");
    nested.finish(false).await.unwrap();
    assert!(matches!(list.get(0).await, Err(Error::SessionClosed)));
    assert_eq!(root.list("same").count().await.unwrap(), 2);
    assert_eq!(peer.list("same").count().await.unwrap(), 1);
    assert!(matches!(
        peer.list("same").deque().await,
        Err(Error::LockTimeout)
    ));
    root.finish(false).await.unwrap();
    assert!(matches!(
        peer.dict("same").get("key").await,
        Err(Error::Missing(_))
    ));
    assert_eq!(peer.list("same").count().await.unwrap(), 1);

    let snapshot = peer.session(Some(false)).await.unwrap();
    assert_eq!(snapshot.list("same").count().await.unwrap(), 1);
    let root = db.transaction().await.unwrap();
    root.list("same").push(json!("published")).await.unwrap();
    root.dict("same").set("key", json!(2), None).await.unwrap();
    root.finish(true).await.unwrap();
    assert_eq!(snapshot.list("same").count().await.unwrap(), 1);
    assert!(matches!(
        snapshot.list("same").push(json!(3)).await,
        Err(Error::SnapshotConflict)
    ));
    snapshot.finish(false).await.unwrap();
    assert_eq!(peer.dict("same").get("key").await.unwrap(), 2);
    assert_eq!(peer.list("same").get(-1).await.unwrap(), "published");
    let lease = peer.session(None).await.unwrap();
    lease.list("same").prepend(json!(0)).await.unwrap();
    lease.finish(true).await.unwrap();
    assert_eq!(peer.list("same").get(0).await.unwrap(), 0);
}

#[tokio::test]
async fn partial_mixed_schema_and_legacy_detection() {
    let cases = [
        ("CREATE TABLE beaver_lists (item_order REAL)", false),
        ("CREATE VIEW __beaver_lists__ AS SELECT 1 AS item_order", false),
        ("CREATE TABLE __beaver_lists__ (item_order REAL); INSERT INTO __beaver_lists__ VALUES (1)", false),
        ("CREATE TABLE __beaver_lists__ (item_order REAL)", false),
        ("CREATE TABLE __beaver_lists__ (item_order TEXT)", false),
        ("CREATE TABLE __beaver_lists__(list_name TEXT NOT NULL COLLATE NOCASE, item_order TEXT NOT NULL, item_value TEXT NOT NULL, PRIMARY KEY(list_name,item_order))", false),
        ("CREATE TABLE __beaver_lists__(list_name TEXT NOT NULL, item_order TEXT NOT NULL, item_value TEXT NOT NULL, PRIMARY KEY(list_name,item_order)) WITHOUT ROWID", false),
        ("CREATE TABLE __beaver_lists__(list_name TEXT NOT NULL, item_order TEXT NOT NULL, item_value TEXT NOT NULL, PRIMARY KEY(list_name,item_order)); CREATE TRIGGER discard BEFORE INSERT ON __beaver_lists__ BEGIN SELECT RAISE(IGNORE); END", false),
        ("CREATE TABLE __beaver_lists__(list_name TEXT NOT NULL, item_order TEXT NOT NULL, item_value TEXT NOT NULL, PRIMARY KEY(list_name,item_order));
          INSERT INTO __beaver_lists__ VALUES ('a','V','7'); PRAGMA user_version=1", true),
    ];
    let dir = tempfile::tempdir().unwrap();
    for (n, (schema, accepted)) in cases.into_iter().enumerate() {
        let file = dir.path().join(format!("{n}.db"));
        let raw = Connection::open(&file).unwrap();
        raw.execute_batch(schema).unwrap();
        let result = Database::open(file.to_str().unwrap().into()).await;
        if accepted {
            let db = result.unwrap();
            if n == cases.len() - 1 {
                assert_eq!(db.list("a").get(0).await.unwrap(), 7);
            }
            db.list("a").push(json!(8)).await.unwrap();
            db.dict("a").set("b", json!(8), None).await.unwrap();
            assert_eq!(db.list("a").pop().await.unwrap(), Some(json!(8)));
        } else {
            assert!(matches!(
                result,
                Err(Error::LegacySchema(_) | Error::UnsupportedSchema(_))
            ));
            assert_eq!(
                raw.query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE name='__beaver_dicts__'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
        }
    }
    for (name, legacy) in [
        ("dict-only.db", ""),
        (
            "dict-with-empty-real.db",
            "CREATE TABLE __beaver_lists__(item_order REAL);",
        ),
    ] {
        let file = dir.path().join(name);
        let raw = Connection::open(&file).unwrap();
        raw.execute_batch(&format!("CREATE TABLE __beaver_dicts__(dict_name TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, expires_at REAL, PRIMARY KEY(dict_name,key));
            INSERT INTO __beaver_dicts__ VALUES ('a','b','42',NULL); {legacy} PRAGMA user_version=1;")).unwrap();
        let result = Database::open(file.to_str().unwrap().into()).await;
        if !legacy.is_empty() {
            assert!(matches!(result, Err(Error::UnsupportedSchema(_))));
            let sql: String = raw.query_row(
                "SELECT sql FROM sqlite_schema WHERE name='__beaver_lists__'", [],
                |row| row.get(0),
            ).unwrap();
            assert!(sql.contains("item_order REAL"));
            continue;
        }
        let db = result.unwrap();
        assert_eq!(db.dict("a").get("b").await.unwrap(), 42);
        assert_eq!(db.list("a").count().await.unwrap(), 0);
    }
}

struct BlockingInput {
    calls: Arc<AtomicUsize>,
    entered: Option<tokio::sync::oneshot::Sender<()>>,
    release: mpsc::Receiver<()>,
}

impl Read for BlockingInput {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(entered) = self.entered.take() {
            output[..2].copy_from_slice(b"1\n");
            entered.send(()).unwrap();
            return Ok(2);
        }
        self.release.recv_timeout(Duration::from_secs(5)).unwrap();
        output[..2].copy_from_slice(b"2\n");
        Ok(2)
    }
}

#[tokio::test]
async fn dropped_load_rolls_back_without_replaying_input() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let list = db.list("cancel");
    list.push(json!("original")).await.unwrap();
    let (enter, entered) = tokio::sync::oneshot::channel();
    let (release, released) = mpsc::channel();
    let calls = Arc::new(AtomicUsize::new(0));
    let input = BufReader::new(BlockingInput {
        calls: calls.clone(),
        entered: Some(enter),
        release: released,
    });
    let worker = list.clone();
    let task = tokio::spawn(async move {
        worker
            .load(Format::JsonLines, LoadStrategy::Overwrite, input)
            .await
    });
    entered.await.unwrap();
    // Ensure the first row was applied and the worker is waiting on its second read.
    tokio::time::timeout(Duration::from_secs(5), async {
        while calls.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    assert_eq!(list.get(0).await.unwrap(), "original");
    assert_eq!(list.count().await.unwrap(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

struct Sink {
    fail: bool,
    published: Arc<AtomicUsize>,
    bytes: Vec<u8>,
}

impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.fail {
            Err(io::Error::other("flush failed"))
        } else {
            Ok(())
        }
    }
}

impl StagedOutput for Sink {
    type Published = Vec<u8>;

    fn publish(self) -> io::Result<Vec<u8>> {
        self.published.fetch_add(1, Ordering::SeqCst);
        Ok(self.bytes)
    }
}

#[tokio::test]
async fn staged_publication_and_corrupt_rows() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("list.db");
    let output = dir.path().join("dump");
    let db = Database::open(file.to_str().unwrap().into()).await.unwrap();
    let list = db.list("output");
    list.push(json!(1)).await.unwrap();
    let published = Arc::new(AtomicUsize::new(0));
    for fail in [true, false] {
        let sink = Sink {
            fail,
            published: published.clone(),
            bytes: Vec::new(),
        };
        let result = list.dump_staged(Format::JsonLines, sink).await;
        if fail {
            assert!(matches!(result, Err(Error::Io(_))));
        } else {
            assert_eq!(result.unwrap(), b"1\n");
        }
    }
    assert_eq!(published.load(Ordering::SeqCst), 1);
    list.dump_file(Format::JsonLines, output.clone())
        .await
        .unwrap();
    let raw = Connection::open(file).unwrap();
    raw.execute(
        "UPDATE __beaver_lists__ SET item_value='{\"x\":1,\"x\":2}'",
        [],
    )
    .unwrap();
    assert!(matches!(list.pop().await, Err(Error::Json(_))));
    assert_eq!(list.count().await.unwrap(), 1);
    assert!(
        list.dump_file(Format::JsonLines, output.clone())
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(output).unwrap(), b"1\n");
}

#[ignore = "requires installed beaver-db==2.5.0; set BEAVER_REFERENCE_PYTHON"]
#[tokio::test]
async fn installed_beaver_25_lists_exchange_both_directions() {
    let python = std::env::var_os("BEAVER_REFERENCE_PYTHON").expect("set BEAVER_REFERENCE_PYTHON");
    let dir = tempfile::tempdir().unwrap();
    let python_db = dir.path().join("python.db");
    let rust_db = dir.path().join("rust.db");
    let run = |phase: &str| {
        let output = std::process::Command::new(&python)
            .args(["-I", "-c", include_str!("list_exchange_25.py"), phase])
            .arg(&python_db)
            .arg(&rust_db)
            .arg(dir.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{phase}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run("write");
    let from_python = Database::open(python_db.to_str().unwrap().into())
        .await
        .unwrap();
    let from_rust = Database::open(rust_db.to_str().unwrap().into())
        .await
        .unwrap();
    assert_eq!(
        from_python.dict("shared").get("origin").await.unwrap(),
        "python"
    );
    from_rust
        .dict("shared")
        .set("origin", json!("rust"), None)
        .await
        .unwrap();
    let expected = [
        Value::Null,
        json!({"unicode":"café 🦫", "integer":u128::MAX, "$serde_json::private::Number":"literal"}),
        json!({"unicode":"café 🦫", "integer":u128::MAX, "$serde_json::private::Number":"literal"}),
        json!([true, "line\nbreak"]),
    ];
    let list = from_python.list("shared");
    assert_eq!(list.iter().await.unwrap().collect::<Vec<_>>(), expected);
    assert!(list.contains(expected[1].clone()).await.unwrap());
    for name in ["shared", "typed"] {
        let source = from_python.list(name);
        let target = from_rust.list(name);
        for (fmt, ext) in [(Format::Json, "json"), (Format::JsonLines, "jsonl")] {
            let file =
                std::fs::File::open(dir.path().join(format!("python-{name}.{ext}"))).unwrap();
            target
                .load(fmt, LoadStrategy::Overwrite, BufReader::new(file))
                .await
                .unwrap();
            assert_eq!(
                target.iter().await.unwrap().collect::<Vec<_>>(),
                source.iter().await.unwrap().collect::<Vec<_>>()
            );
            target
                .dump_file(fmt, dir.path().join(format!("rust-{name}.{ext}")))
                .await
                .unwrap();
        }
    }
    list.insert(1, json!("middle")).await.unwrap();
    list.push(json!("rust")).await.unwrap();
    drop(list);
    drop(from_python);
    drop(from_rust);
    run("read");
    let reread = Database::open(rust_db.to_str().unwrap().into())
        .await
        .unwrap();
    assert_eq!(
        reread.list("shared").get(-1).await.unwrap(),
        "python append"
    );
}

#[tokio::test]
async fn sql_constraint_after_first_import_row_preserves_outer_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("constraint.db");
    let db = Database::open(file.to_str().unwrap().into()).await.unwrap();
    let raw = Connection::open(file).unwrap();
    raw.execute_batch("CREATE UNIQUE INDEX unique_item ON __beaver_lists__(list_name,item_value)")
        .unwrap();
    db.list("source").push(json!(0)).await.unwrap();

    db.list("source").push(json!(2)).await.unwrap();
    let tx = db.transaction().await.unwrap();
    let source = tx.list("source");
    assert!(matches!(source.set(1, json!(0)).await, Err(Error::Sql(_))));
    tx.dict("other")
        .set("keep", json!(true), None)
        .await
        .unwrap();
    assert!(matches!(
        source
            .load(
                Format::Json,
                LoadStrategy::Overwrite,
                Cursor::new(r#"{"items":[1,1]}"#)
            )
            .await,
        Err(Error::Sql(_))
    ));
    assert_eq!(source.get(0).await.unwrap(), 0);
    assert_eq!(source.count().await.unwrap(), 2);
    tx.finish(true).await.unwrap();
    assert_eq!(db.dict("other").get("keep").await.unwrap(), true);
}

#[tokio::test]
async fn random_operations_match_a_vector() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let list = db.list("random");
    let mut reference = Vec::new();
    let mut seed = 0xc0de_u64;
    for step in 0..1_000 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let index = (seed >> 32) as usize % (reference.len() + 1);
        let value = json!(step % 23);
        match (seed >> 16) % 7 {
            0 => {
                list.push(value.clone()).await.unwrap();
                reference.push(value);
            }
            1 => {
                list.prepend(value.clone()).await.unwrap();
                reference.insert(0, value);
            }
            2 => {
                list.insert(index as i64, value.clone()).await.unwrap();
                reference.insert(index, value);
            }
            3 => assert_eq!(list.pop().await.unwrap(), reference.pop()),
            4 if !reference.is_empty() => {
                assert_eq!(list.deque().await.unwrap(), Some(reference.remove(0)))
            }
            5 if index < reference.len() => {
                list.set(index as i64, value.clone()).await.unwrap();
                reference[index] = value;
            }
            6 if index < reference.len() => {
                list.delete(index as i64).await.unwrap();
                reference.remove(index);
            }
            _ => {}
        }
        assert!(
            list.iter().await.unwrap().eq(reference.iter().cloned()),
            "step {step}"
        );
    }
}

#[tokio::test]
async fn accepted_nesting_round_trips_through_both_formats() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let source = db.list("source");
    let destination = db.list("destination");
    let value = (0..125).fold(Value::Null, |value, n| {
        if n % 2 == 0 {
            Value::Array(vec![value])
        } else {
            Value::Object([("child".into(), value)].into_iter().collect())
        }
    });
    source.push(value.clone()).await.unwrap();
    for format in [Format::Json, Format::JsonLines] {
        let bytes = source.dump(format, Vec::new()).await.unwrap();
        destination
            .load(format, LoadStrategy::Overwrite, Cursor::new(bytes))
            .await
            .unwrap();
        assert_eq!(destination.get(0).await.unwrap(), value);
    }
    let excessive = Value::Array(vec![value]);
    assert!(matches!(
        source.push(excessive.clone()).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        source.set(0, excessive.clone()).await,
        Err(Error::Invalid(_))
    ));
    let mut input = serde_json::to_vec(&excessive).unwrap();
    input.push(b'\n');
    assert!(matches!(
        source
            .load(
                Format::JsonLines,
                LoadStrategy::Overwrite,
                Cursor::new(input)
            )
            .await,
        Err(Error::Json(_))
    ));
    assert_eq!(source.count().await.unwrap(), 1);
}

#[tokio::test]
async fn stale_read_transaction_times_out_while_writer_still_holds_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("promotion.db").to_str().unwrap().to_owned();
    let writer = Database::open(file.clone()).await.unwrap();
    let reader = Database::open_with_timeout(file, Duration::from_millis(30))
        .await
        .unwrap();
    writer.list("snapshot").push(json!(1)).await.unwrap();
    let snapshot = reader.session(Some(false)).await.unwrap();
    let list = snapshot.list("snapshot");
    assert_eq!(list.get(0).await.unwrap(), 1);
    let lock = writer.transaction().await.unwrap();
    lock.list("snapshot").push(json!(2)).await.unwrap();
    assert!(matches!(list.push(json!(3)).await, Err(Error::LockTimeout)));
    assert_eq!(list.count().await.unwrap(), 1);
    snapshot.finish(false).await.unwrap();
    lock.finish(true).await.unwrap();
    assert_eq!(reader.list("snapshot").get(-1).await.unwrap(), 2);
}

struct WriteLimit(usize);

impl Write for WriteLimit {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.0.min(bytes.len());
        if count == 0 {
            return Err(io::Error::other("destination full"));
        }
        self.0 -= count;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn dump_errors_at_every_partial_write_boundary() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let list = db.list("output");
    list.write_batch(vec![json!({"nested":[1,2]}), json!("second")], vec![])
        .await
        .unwrap();
    for format in [Format::Json, Format::JsonLines] {
        let complete = list.dump(format, Vec::new()).await.unwrap();
        for limit in 0..complete.len() {
            assert!(
                list.dump(format, WriteLimit(limit)).await.is_err(),
                "limit {limit}"
            );
        }
        assert!(list.dump(format, WriteLimit(complete.len())).await.is_ok());
    }
    assert_eq!(list.count().await.unwrap(), 2);
}

#[tokio::test]
async fn live_sql_errors_propagate_without_losing_items() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("live.db");
    let db = Database::open(file.to_str().unwrap().into()).await.unwrap();
    let list = db.list("updated-externally");
    list.push(json!("original")).await.unwrap();
    let raw = Connection::open(&file).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER reject_delete BEFORE DELETE ON __beaver_lists__
        BEGIN SELECT RAISE(ABORT, 'external policy'); END;",
    )
    .unwrap();
    assert!(matches!(list.clear().await, Err(Error::Sql(_))));
    assert!(matches!(list.delete(0).await, Err(Error::Sql(_))));
    assert!(matches!(list.pop().await, Err(Error::Sql(_))));
    assert_eq!(list.get(0).await.unwrap(), "original");

    raw.execute_batch(
        "DROP TRIGGER reject_delete; ALTER TABLE __beaver_lists__ RENAME TO offline_lists;",
    )
    .unwrap();
    assert!(matches!(list.count().await, Err(Error::Sql(_))));
    assert!(matches!(
        list.dump(Format::JsonLines, Vec::new()).await,
        Err(Error::Sql(_))
    ));
    raw.execute_batch("ALTER TABLE offline_lists RENAME TO __beaver_lists__;")
        .unwrap();
    assert_eq!(list.get(0).await.unwrap(), "original");
}
