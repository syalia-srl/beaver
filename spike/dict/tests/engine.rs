use beaver_dict::{Database, Error, Format, LoadStrategy, PageSize};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io::Cursor, process::Command, time::Duration};

#[derive(Debug, Deserialize, PartialEq, Serialize)]
struct Profile {
    name: String,
    count: u128,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
struct JsonPayload {
    #[serde(rename = "$serde_json::private::Number")]
    label: String,
    #[serde(deserialize_with = "beaver_dict::deserialize_json_value")]
    nested: Value,
    integer: u128,
}

#[tokio::test]
async fn json_properties_and_numbers_survive_storage_and_interchange() {
    use beaver_dict::{parse_json, parse_json_slice};

    const PROPERTY: &str = "$serde_json::private::Number";
    let nested = json!([{(PROPERTY): "42"}, {(PROPERTY): "label", "second": 42}]);
    let literal = r#"[{"$serde_json::private::Number":"42"},{"\u0024serde_json::private::Number":"label","second":42}]"#;
    assert_eq!(parse_json(literal).unwrap(), nested);
    assert_eq!(parse_json_slice(literal.as_bytes()).unwrap(), nested);
    assert!(parse_json(&format!("{literal} null")).is_err());
    assert_eq!(parse_json("42").unwrap(), json!(42));
    assert_eq!(
        parse_json("340282366920938463463374607431768211456")
            .unwrap()
            .to_string(),
        "340282366920938463463374607431768211456"
    );

    let db = Database::open(":memory:".into()).await.unwrap();
    let plain = db.dict("plain");
    let vault = db.encrypted_dict("vault", "fixture".into()).await.unwrap();
    let payload = JsonPayload {
        label: "42".into(),
        nested: nested.clone(),
        integer: u128::MAX,
    };
    plain.set_typed("item", &payload, None).await.unwrap();
    assert_eq!(
        plain.get_typed::<JsonPayload>("item").await.unwrap(),
        payload
    );

    let dir = tempfile::tempdir().unwrap();
    let item = format!(
        r#"{{"key":"item","value":{{"\u0024serde_json::private::Number":"42","nested":{literal},"integer":{}}}}}"#,
        u128::MAX
    );
    for format in [Format::Json, Format::JsonLines] {
        let input = match format {
            Format::Json => format!(r#"{{"items":[{item}]}}"#),
            Format::JsonLines => format!("{item}\n"),
        };
        vault
            .import(
                format,
                LoadStrategy::Overwrite,
                Cursor::new(input.into_bytes()),
            )
            .await
            .unwrap();
        assert_eq!(
            vault.get_typed::<JsonPayload>("item").await.unwrap(),
            payload
        );
        let path = dir.path().join("dump");
        vault.export_file(format, path.clone()).await.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(&u128::MAX.to_string()));
        assert!(text.contains(&format!(r#""{PROPERTY}":"42""#)));
        plain
            .import(
                format,
                LoadStrategy::Overwrite,
                std::io::BufReader::new(std::fs::File::open(path).unwrap()),
            )
            .await
            .unwrap();
        assert_eq!(
            plain.get_typed::<JsonPayload>("item").await.unwrap(),
            payload
        );
    }

    let tx = db.transaction().await.unwrap();
    tx.call(
        "batch".into(),
        "plain".into(),
        String::new(),
        json!([["batch", nested, null]]),
        None,
    )
    .await
    .unwrap();
    tx.finish(true).await.unwrap();
    assert_eq!(plain.get("batch").await.unwrap(), nested);
}

#[tokio::test]
async fn typed_roundtrip_and_keyset_pages() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let d = db.dict("profiles");
    let profile = Profile {
        name: "café".into(),
        count: u128::MAX,
    };
    d.set_typed("", &profile, None).await.unwrap();
    d.set("a", Value::Null, None).await.unwrap();
    d.set("a\0b", json!(2), None).await.unwrap();
    assert_eq!(d.get_typed::<Profile>("").await.unwrap(), profile);
    assert_eq!(d.fetch("a", json!(99)).await.unwrap(), Value::Null);
    assert!(matches!(
        db.dict("other").get("").await,
        Err(Error::Missing(_))
    ));
    let tx = db.session(Some(false)).await.unwrap();
    let mut cursor = d.in_session(&tx).items_cursor(PageSize::new(1).unwrap());
    for expected in ["", "a", "a\0b"] {
        assert_eq!(cursor.next_page().await.unwrap()[0].0, expected);
    }
    assert!(cursor.next_page().await.unwrap().is_empty());
    tx.finish(false).await.unwrap();
}

#[tokio::test]
async fn expiration_matches_25_and_is_transactional() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let d = db.dict("cache");
    d.set("old", json!(1), Some(0.001)).await.unwrap();
    d.set("future", json!(2), Some(600.)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(d.contains("old").await.unwrap());
    assert_eq!(d.count().await.unwrap(), 2);
    assert_eq!(d.items().await.unwrap().len(), 2);
    let tx = db.transaction().await.unwrap();
    assert_eq!(tx.dict("cache").pop("old", json!(0)).await.unwrap(), 0);
    assert_eq!(tx.dict("cache").count().await.unwrap(), 1);
    tx.finish(false).await.unwrap();
    assert!(d.contains("old").await.unwrap());
    assert!(matches!(d.get("old").await, Err(Error::Missing(_))));
    assert!(!d.contains("old").await.unwrap());
    d.set("future", json!(3), None).await.unwrap();
    for ttl in [f64::NAN, f64::INFINITY, 0., -1.] {
        assert!(matches!(
            d.set("future", json!(4), Some(ttl)).await,
            Err(Error::InvalidTtl)
        ));
    }
    assert_eq!(d.get("future").await.unwrap(), 3);
}

#[tokio::test]
async fn nesting_timeout_abort_and_rollback_across_connections() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("locking.db").to_string_lossy().into_owned();
    let db = Database::open(path.clone()).await.unwrap();
    let peer = Database::open(path).await.unwrap();
    let root = db.transaction().await.unwrap();
    let child = root.nested().await.unwrap();
    child.dict("d").set("a", json!(1), None).await.unwrap();
    child.finish(false).await.unwrap();
    assert!(matches!(
        child.dict("d").get("a").await,
        Err(Error::SessionClosed)
    ));
    assert_eq!(root.dict("d").get("a").await.unwrap(), 1);
    for waiting in [&db, &peer] {
        assert!(matches!(
            waiting
                .session_with_timeout(Some(true), Duration::from_millis(30))
                .await,
            Err(Error::LockTimeout)
        ));
    }
    let mut waiting = Box::pin(peer.transaction());
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut waiting)
            .await
            .is_err()
    );
    drop(waiting);
    let mut local_waiting = Box::pin(db.transaction());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut local_waiting)
            .await
            .is_err()
    );
    drop(local_waiting);
    let stale_dict = root.dict("d");
    let stale_child = root.nested().await.unwrap();
    drop(root);
    assert!(matches!(
        stale_dict.get("a").await,
        Err(Error::SessionClosed)
    ));
    assert!(matches!(
        stale_child.dict("d").get("a").await,
        Err(Error::SessionClosed)
    ));
    assert!(matches!(
        peer.dict("d").get("a").await,
        Err(Error::Missing(_))
    ));
    let root = db.transaction().await.unwrap();
    root.nested()
        .await
        .unwrap()
        .dict("d")
        .set("a", json!(2), None)
        .await
        .unwrap();
    root.finish(true).await.unwrap();
    assert_eq!(peer.dict("d").get("a").await.unwrap(), 2);
}

#[tokio::test]
async fn malformed_import_preserves_rows_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("import.db").to_string_lossy().into_owned();
    for (format, broken) in [
        (
            Format::Json,
            r#"{"items":[{"key":"a","value":2}]} trailing"#,
        ),
        (
            Format::Json,
            r#"{"items":[{"key":"a","value":2},{"key":"b"}]}"#,
        ),
        (Format::Json, r#"{"metadata":{"type":"Dict"}}"#),
        (Format::JsonLines, "{\"key\":\"a\",\"value\":2}\n{bad}\n"),
    ] {
        for strategy in [LoadStrategy::Append, LoadStrategy::Overwrite] {
            let db = Database::open(path.clone()).await.unwrap();
            let d = db.dict("d");
            d.set("persist", json!(1), None).await.unwrap();
            assert!(matches!(
                d.import(format, strategy, Cursor::new(broken)).await,
                Err(Error::Json(_))
            ));
            drop(d);
            drop(db);
            let db = Database::open(path.clone()).await.unwrap();
            assert_eq!(
                db.dict("d").items().await.unwrap(),
                [("persist".into(), json!(1))]
            );
        }
    }
}

#[tokio::test]
async fn import_strategies_and_snapshot_exports() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let source = db.dict("source");
    source
        .set("a", json!({"unicode":"café","lines":"a\nb"}), Some(60.))
        .await
        .unwrap();
    source.set("b", Value::Null, None).await.unwrap();
    for format in [Format::Json, Format::JsonLines] {
        let bytes = source.export(format, Vec::new()).await.unwrap();
        if format == Format::Json {
            let document: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                document["metadata"],
                json!({"type":"Dict","name":"source","count":2,"encrypted":false})
            );
        }
        let target = db.dict("target");
        target.set("extra", json!(0), None).await.unwrap();
        target.set("a", json!(0), None).await.unwrap();
        target
            .import(format, LoadStrategy::Append, Cursor::new(bytes.clone()))
            .await
            .unwrap();
        assert_eq!(
            target.get("a").await.unwrap(),
            source.get("a").await.unwrap()
        );
        assert_eq!(target.count().await.unwrap(), 3);
        target
            .import(format, LoadStrategy::Overwrite, Cursor::new(bytes))
            .await
            .unwrap();
        assert_eq!(target.items().await.unwrap(), source.items().await.unwrap());
    }

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("export.db");
    let dest = dir.path().join("dump.json");
    std::fs::write(&dest, "previous output").unwrap();
    let db = Database::open(db_path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let d = db.dict("source");
    d.set("a", json!(1), None).await.unwrap();
    let sqlite = rusqlite::Connection::open(&db_path).unwrap();
    sqlite
        .execute(
            "INSERT INTO __beaver_dicts__ VALUES('source','b','broken',NULL)",
            [],
        )
        .unwrap();
    assert!(d.export_file(Format::Json, dest.clone()).await.is_err());
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "previous output");
    d.delete("b").await.unwrap();
    d.export_file(Format::Json, dest.clone()).await.unwrap();
    let doc: Value = serde_json::from_slice(&std::fs::read(dest).unwrap()).unwrap();
    assert_eq!(doc["items"], json!([{"key":"a","value":1}]));
}

#[tokio::test]
async fn schema_refusals_and_namespace_protection() {
    let dir = tempfile::tempdir().unwrap();
    for (i, ddl) in [
        "CREATE TABLE beaver_dicts(value TEXT); PRAGMA user_version=1",
        "PRAGMA user_version=2",
        "CREATE TABLE __beaver_dicts__(value TEXT)",
        "CREATE TABLE __beaver_dicts__(dict_name TEXT COLLATE NOCASE NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, expires_at REAL, PRIMARY KEY(dict_name, key))",
        "CREATE VIEW __beaver_dicts__ AS SELECT 1",
        "PRAGMA application_id=99",
    ].into_iter().enumerate() {
        let path = dir.path().join(format!("{i}.db"));
        let sqlite = rusqlite::Connection::open(&path).unwrap();
        sqlite.execute_batch(ddl).unwrap();
        assert!(matches!(
            Database::open(path.to_string_lossy().into_owned()).await,
            Err(Error::UnsupportedSchema(_) | Error::LegacySchema(_)),
        ));
        let tables: i64 = sqlite.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name='__beaver_dicts__'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(tables, i64::from(i == 2 || i == 3));
    }
    let db = Database::open(":memory:".into()).await.unwrap();
    for name in ["__metadata__", "__security__", "__beaver_event_registry__"] {
        assert!(beaver_dict::is_system_name(name));
        assert!(db.dict(name).is_system());
        assert!(matches!(
            db.dict(name).clear().await,
            Err(Error::ReservedNamespace(_))
        ));
        assert!(matches!(
            db.encrypted_dict(name, "test".into()).await,
            Err(Error::ReservedNamespace(_))
        ));
    }
    assert!(!beaver_dict::is_system_name("plain"));
    assert!(!db.dict("plain").is_system());
    assert!(matches!(
        db.dict("").clear().await,
        Err(Error::Invalid(_))
    ));
}

#[tokio::test]
async fn encrypted_dictionary_fails_closed() {
    let db = Database::open(":memory:".into()).await.unwrap();
    let plain = db.dict("vault");
    let vault = db.encrypted_dict("vault", "test".into()).await.unwrap();
    vault.set("a", json!(42), None).await.unwrap();
    assert!(matches!(
        plain.count().await,
        Err(Error::CredentialsRequired)
    ));
    for key in ["a", "missing"] {
        assert!(matches!(
            plain.get(key).await,
            Err(Error::CredentialsRequired)
        ));
    }
    assert!(matches!(
        plain.set("a", json!(0), None).await,
        Err(Error::CredentialsRequired)
    ));
    assert!(matches!(
        plain.clear().await,
        Err(Error::CredentialsRequired)
    ));
    assert!(matches!(
        db.encrypted_dict("vault", "wrong".into()).await,
        Err(Error::IncorrectCredentials)
    ));
    assert_eq!(vault.get("a").await.unwrap(), 42);
    db.dict("plain").set("a", json!(1), None).await.unwrap();
    assert!(matches!(
        db.encrypted_dict("plain", "test".into()).await,
        Err(Error::PlaintextDictionary)
    ));
    let tx = db.transaction().await.unwrap();
    tx.encrypted_dict("rollback", "test".into())
        .await
        .unwrap()
        .set("a", json!(42), None)
        .await
        .unwrap();
    tx.finish(false).await.unwrap();
    assert_eq!(db.dict("rollback").count().await.unwrap(), 0);
}

#[tokio::test]
#[ignore = "requires REFERENCE_PYTHON with beaver-db[security]==2.5.0"]
async fn released_25_encryption_and_dump_exchange() {
    let python = std::env::var_os("REFERENCE_PYTHON").expect("set REFERENCE_PYTHON");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("exchange.db");
    let dump = dir.path().join("exchange.json");
    let run = |phase| {
        let output = Command::new(&python)
            .arg("-c")
            .arg(include_str!("exchange_25.py"))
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
    let db = Database::open(path.to_string_lossy().into_owned())
        .await
        .unwrap();
    let vault = db.encrypted_dict("python", "test-🔑".into()).await.unwrap();
    assert_eq!(
        vault.get("python").await.unwrap(),
        json!({"unicode":"café","integer":u128::MAX,"nested":{"$serde_json::private::Number":"42"}})
    );
    vault
        .set(
            "rust",
            json!({"value":42,"nested":{"$serde_json::private::Number":"42","second":7}}),
            None,
        )
        .await
        .unwrap();
    let from_rust = db.encrypted_dict("rust", "test-🔑".into()).await.unwrap();
    for (format, extension) in [(Format::Json, "json"), (Format::JsonLines, "jsonl")] {
        let interchange = dump.with_extension(extension);
        from_rust
            .import(
                format,
                LoadStrategy::Overwrite,
                std::io::BufReader::new(std::fs::File::open(&interchange).unwrap()),
            )
            .await
            .unwrap();
        assert_eq!(
            from_rust.get("python").await.unwrap(),
            json!({"unicode":"café","integer":u128::MAX,"nested":{"$serde_json::private::Number":"42"}})
        );
        from_rust.export_file(format, interchange).await.unwrap();
    }
    drop(from_rust);
    drop(vault);
    drop(db);
    run("read");
}

#[tokio::test]
async fn canceled_import_rolls_back_while_input_is_pending() {
    use std::io::{self, BufReader, Read};
    use std::sync::mpsc;

    struct PausedInput {
        data: Cursor<&'static [u8]>,
        notify: Option<tokio::sync::oneshot::Sender<()>>,
        resume: mpsc::Receiver<()>,
    }

    impl Read for PausedInput {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let size = self.data.read(buffer)?;
            if size == 0
                && let Some(notify) = self.notify.take()
            {
                notify.send(()).unwrap();
                self.resume.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            Ok(size)
        }
    }

    let db = Database::open(":memory:".into()).await.unwrap();
    let dict = db.dict("data");
    dict.set("original", json!(1), None).await.unwrap();
    let (notify, mut started) = tokio::sync::oneshot::channel();
    let (resume, receiver) = mpsc::channel();
    let input = BufReader::new(PausedInput {
        data: Cursor::new(b"{\"key\":\"new\",\"value\":2}\n"),
        notify: Some(notify),
        resume: receiver,
    });
    let mut import = Box::pin(dict.import(Format::JsonLines, LoadStrategy::Overwrite, input));
    tokio::select! {
        _ = &mut import => panic!("import finished before the reader resumed"),
        result = &mut started => result.unwrap(),
    }
    drop(import);
    resume.send(()).unwrap();
    assert_eq!(dict.items().await.unwrap(), [("original".into(), json!(1))]);
}
