use beaver_dict::{Database, Doc, DocQuery, Docs, Error, Format, LoadStrategy, Operator};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::io::Cursor;
use tempfile::tempdir;

async fn database() -> Database {
    Database::open(":memory:".into()).await.unwrap()
}

fn body(value: Value) -> String {
    serde_json::to_string(&value).unwrap()
}

async fn seed(docs: &Docs) {
    for (id, value) in [
        (
            "a0",
            json!({"title": "running fast", "meta": {"n": 1, "tag": "x"}}),
        ),
        (
            "a1",
            json!({"title": "walking slowly", "meta": {"n": 2, "tag": "y"}}),
        ),
        ("a2", json!({"title": "runner wins", "meta": {"n": 3}})),
        (
            "a3",
            json!({"title": "unrelated", "meta": {"n": 4, "tag": "x"}}),
        ),
    ] {
        docs.index_raw(id.into(), body(value), true, true)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn factory_and_document_round_trip() {
    let db = database().await;
    assert!(matches!(
        db.docs(""),
        Err(Error::Invalid(message)) if message.contains("nonempty")
    ));
    let docs = db.docs("records").unwrap();
    assert_eq!(docs.count().await.unwrap(), 0);

    docs.index_raw(
        "one".into(),
        "{\"z\":1,\"a\":{\"b\":\"text\"}}".into(),
        true,
        true,
    )
    .await
    .unwrap();
    docs.index_raw("two".into(), "{\"z\":2}".into(), true, false)
        .await
        .unwrap();
    assert_eq!(docs.count().await.unwrap(), 2);
    assert_eq!(
        docs.get_raw("one").await.unwrap(),
        Doc {
            id: "one".into(),
            body: "{\"z\":1,\"a\":{\"b\":\"text\"}}".into()
        }
    );
    assert!(matches!(
        docs.get_raw("missing").await,
        Err(Error::Missing(id)) if id == "missing"
    ));

    let many = docs
        .get_many_raw(vec!["two".into(), "missing".into(), "one".into()])
        .await
        .unwrap();
    assert_eq!(
        many.into_iter().map(|doc| doc.id).collect::<Vec<_>>(),
        ["one", "two"]
    );
    assert!(docs.get_many_raw(Vec::new()).await.unwrap().is_empty());

    // Replacing a document keeps one row and moves it in id order.
    docs.index_raw("one".into(), "{\"z\":9}".into(), true, true)
        .await
        .unwrap();
    assert_eq!(docs.count().await.unwrap(), 2);
    assert_eq!(
        docs.snapshot_raw()
            .await
            .unwrap()
            .into_iter()
            .map(|doc| doc.id)
            .collect::<Vec<_>>(),
        ["one", "two"]
    );

    docs.drop("one").await.unwrap();
    docs.drop("one").await.unwrap();
    assert_eq!(docs.count().await.unwrap(), 1);
    docs.clear().await.unwrap();
    assert_eq!(docs.count().await.unwrap(), 0);
}

#[tokio::test]
async fn bodies_must_be_json_and_are_stored_verbatim() {
    let db = database().await;
    let docs = db.docs("records").unwrap();
    for invalid in ["", "not json", "{\"a\":}"] {
        let error = docs
            .index_raw("bad".into(), invalid.into(), true, true)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Json(_)), "{error}");
    }
    assert_eq!(docs.count().await.unwrap(), 0);

    let text = "{ \"b\" : 1, \"a\" : [\"two\", 2] }";
    docs.index_raw("kept".into(), text.into(), true, false)
        .await
        .unwrap();
    assert_eq!(docs.get_raw("kept").await.unwrap().body, text);
}

#[tokio::test]
async fn full_text_search_stems_and_restricts_fields() {
    let db = database().await;
    let docs = db.docs("records").unwrap();
    seed(&docs).await;

    let all = docs
        .query_raw(DocQuery {
            fts: Some("run".into()),
            ..DocQuery::default()
        })
        .await
        .unwrap();
    // Porter stems "running" to "run"; "runner" keeps its own token.
    assert_eq!(
        all.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["a0"]
    );
    assert!(all.iter().all(|row| row.score.unwrap() < 0.0));

    let nested = docs
        .query_raw(DocQuery {
            fts: Some("x".into()),
            on: vec!["meta.tag".into()],
            ..DocQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(
        nested.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["a0", "a3"]
    );

    let wrong_field = docs
        .query_raw(DocQuery {
            fts: Some("x".into()),
            on: vec!["title".into()],
            ..DocQuery::default()
        })
        .await
        .unwrap();
    assert!(wrong_field.is_empty());

    // FTS5 syntax belongs to the query, so it is invalid input, not a fault.
    let error = docs
        .query_raw(DocQuery {
            fts: Some("what's this?".into()),
            ..DocQuery::default()
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::Invalid(ref message) if message.contains("fts5")),
        "{error}"
    );

    let empty = docs
        .query_raw(DocQuery {
            fts: Some(String::new()),
            ..DocQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(empty.len(), 4);
    assert!(empty.iter().all(|row| row.score.is_none()));
}

#[tokio::test]
async fn fuzzy_search_counts_prefix_trigrams() {
    let db = database().await;
    let docs = db.docs("records").unwrap();
    seed(&docs).await;

    let rows = docs
        .query_raw(DocQuery {
            fuzzy: Some("runni".into()),
            ..DocQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["a0", "a2"]
    );
    assert!(rows.iter().all(|row| row.score.unwrap() > 0.0));

    // Case folds before trigrams are cut.
    let upper = docs
        .query_raw(DocQuery {
            fuzzy: Some("RUNNI".into()),
            ..DocQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(
        upper.iter().map(|row| row.score).collect::<Vec<_>>(),
        rows.iter().map(|row| row.score).collect::<Vec<_>>()
    );

    // An empty query is no clause at all; a short one has no trigrams and
    // returns no rows without touching SQL.
    assert_eq!(
        docs.query_raw(DocQuery {
            fuzzy: Some(String::new()),
            ..DocQuery::default()
        })
        .await
        .unwrap()
        .len(),
        4
    );
    assert!(
        docs.query_raw(DocQuery {
            fuzzy: Some("ru".into()),
            ..DocQuery::default()
        })
        .await
        .unwrap()
        .is_empty()
    );

    // Re-indexing without fuzzy drops the stale trigram rows.
    docs.index_raw(
        "a0".into(),
        body(json!({"title": "running fast"})),
        true,
        false,
    )
    .await
    .unwrap();
    let rows = docs
        .query_raw(DocQuery {
            fuzzy: Some("runni".into()),
            ..DocQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["a2"]
    );
}

#[tokio::test]
async fn filters_sort_and_pages_match_the_released_sql() {
    let db = database().await;
    let docs = db.docs("records").unwrap();
    seed(&docs).await;

    let filtered = |operator, value| DocQuery {
        filters: vec![beaver_dict::Filter {
            path: "meta.n".into(),
            operator,
            value,
        }],
        ..DocQuery::default()
    };
    for (operator, value, expected) in [
        (Operator::Eq, json!(2), vec!["a1"]),
        (Operator::Ne, json!(2), vec!["a0", "a2", "a3"]),
        (Operator::Gt, json!(2), vec!["a2", "a3"]),
        (Operator::Ge, json!(3), vec!["a2", "a3"]),
        (Operator::Lt, json!(3), vec!["a0", "a1"]),
        (Operator::Le, json!(2), vec!["a0", "a1"]),
    ] {
        let rows = docs.query_raw(filtered(operator, value)).await.unwrap();
        assert_eq!(
            rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            expected,
            "{operator:?}"
        );
        assert!(rows.iter().all(|row| row.score.is_none()));
    }

    // Comparing a missing field is NULL, which no predicate accepts.
    let absent = docs
        .query_raw(DocQuery {
            filters: vec![beaver_dict::Filter {
                path: "meta.tag".into(),
                operator: Operator::Eq,
                value: json!("x"),
            }],
            ..DocQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(
        absent.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["a0", "a3"]
    );

    let sorted = docs
        .query_raw(DocQuery {
            sort: vec![("meta.n".into(), beaver_dict::Order::Desc)],
            ..DocQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(
        sorted.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["a3", "a2", "a1", "a0"]
    );

    for (limit, offset, expected) in [
        (Some(-1), None, vec!["a0", "a1", "a2", "a3"]),
        (Some(-8), Some(1), vec!["a1", "a2", "a3"]),
        (None, Some(2), vec!["a0", "a1", "a2", "a3"]),
        (Some(2), Some(-1), vec!["a0", "a1"]),
        (Some(2), Some(1), vec!["a1", "a2"]),
        (Some(0), Some(1), vec![]),
        (Some(-1), Some(10), vec![]),
    ] {
        let rows = docs
            .query_raw(DocQuery {
                limit,
                offset,
                ..DocQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(
            rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            expected,
            "limit={limit:?}, offset={offset:?}"
        );
    }

    let rows = docs
        .query_raw(DocQuery {
            fts: Some("x".into()),
            filters: vec![beaver_dict::Filter {
                path: "meta.n".into(),
                operator: Operator::Ge,
                value: json!(1),
            }],
            sort: vec![("meta.n".into(), beaver_dict::Order::Asc)],
            limit: Some(-1),
            offset: Some(1),
            ..DocQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["a3"]
    );
}

#[tokio::test]
async fn filter_values_must_be_scalars() {
    let db = database().await;
    let docs = db.docs("records").unwrap();
    seed(&docs).await;
    for value in [json!([1]), json!({"a": 1})] {
        let error = docs
            .query_raw(DocQuery {
                filters: vec![beaver_dict::Filter {
                    path: "meta.n".into(),
                    operator: Operator::Eq,
                    value,
                }],
                ..DocQuery::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Invalid(_)), "{error}");
    }
}

#[tokio::test]
async fn dump_and_load_both_formats() {
    let db = database().await;
    let docs = db.docs("records").unwrap();
    seed(&docs).await;

    let document = docs.dump(Format::Json, Vec::new()).await.unwrap();
    let text = String::from_utf8(document.clone()).unwrap();
    let envelope: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        envelope["metadata"],
        json!({"type": "Documents", "name": "records", "count": 4})
    );
    assert_eq!(envelope["items"][0]["id"], "a0");
    assert_eq!(envelope["items"][0]["body"]["title"], "running fast");

    let lines = docs.dump(Format::JsonLines, Vec::new()).await.unwrap();
    let lines = String::from_utf8(lines).unwrap();
    assert_eq!(lines.lines().count(), 4);
    assert_eq!(
        serde_json::from_str::<Value>(lines.lines().next().unwrap()).unwrap()["id"],
        "a0"
    );

    let other = db.docs("other").unwrap();
    for format in [Format::Json, Format::JsonLines] {
        let payload = if format == Format::Json {
            document.clone()
        } else {
            lines.as_bytes().to_vec()
        };
        other
            .load(
                format,
                LoadStrategy::Overwrite,
                Cursor::new(payload.clone()),
            )
            .await
            .unwrap();
        assert_eq!(other.count().await.unwrap(), 4);
        assert_eq!(
            other.get_raw("a2").await.unwrap(),
            docs.get_raw("a2").await.unwrap()
        );

        // Append replaces repeated ids and keeps the rest.
        docs.index_raw("extra".into(), body(json!({"title": "extra"})), true, false)
            .await
            .unwrap();
        other
            .load(format, LoadStrategy::Append, Cursor::new(payload))
            .await
            .unwrap();
        assert_eq!(other.count().await.unwrap(), 4);
    }

    // Load reindexes full text only, matching the released client: the
    // destination can answer FTS but has no trigram rows for the imported ids.
    let rows = other
        .query_raw(DocQuery {
            fts: Some("run".into()),
            ..DocQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["a0"]
    );
    assert!(
        other
            .query_raw(DocQuery {
                fuzzy: Some("runni".into()),
                ..DocQuery::default()
            })
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn load_rejects_bad_documents_without_touching_the_store() {
    let db = database().await;
    let docs = db.docs("records").unwrap();
    seed(&docs).await;

    for (format, payload, message) in [
        (Format::Json, "[]", "object"),
        (Format::Json, "{\"items\":1}", "items"),
        (Format::Json, "{\"items\":[{\"id\":\"x\"}]}", "body"),
        (Format::Json, "{\"items\":[{\"body\":{}}]}", "id"),
        (Format::Json, "{\"items\":[1]}", "object"),
        (Format::JsonLines, "{}\n", "id"),
    ] {
        let error = docs
            .load(
                format,
                LoadStrategy::Overwrite,
                Cursor::new(payload.as_bytes().to_vec()),
            )
            .await;
        let error = error.unwrap_err();
        assert!(
            matches!(error, Error::Invalid(ref text) if text.contains(message)),
            "{message}: {error}"
        );
        assert_eq!(docs.count().await.unwrap(), 4);
    }

    // An empty document imports nothing and clears first, as overwrite says.
    docs.load(
        Format::Json,
        LoadStrategy::Overwrite,
        Cursor::new(b"{\"items\":[]}".to_vec()),
    )
    .await
    .unwrap();
    assert_eq!(docs.count().await.unwrap(), 0);
}

#[tokio::test]
async fn a_broken_row_fails_the_dump_instead_of_vanishing() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("broken.db");
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    let docs = db.docs("records").unwrap();
    seed(&docs).await;
    drop(db);
    let raw = Connection::open(&path).unwrap();
    raw.execute(
        "UPDATE __beaver_documents__ SET data='not json' WHERE item_id='a1'",
        [],
    )
    .unwrap();
    raw.close();
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    let docs = db.docs("records").unwrap();
    let error = docs.dump(Format::Json, Vec::new()).await.unwrap_err();
    assert!(matches!(error, Error::Json(_)), "{error}");
}

#[tokio::test]
async fn batches_and_transaction_scopes() {
    let db = database().await;
    let docs = db.docs("records").unwrap();
    docs.index_many_raw(vec![
        ("b0".into(), body(json!({"title": "one"})), true, true),
        ("b1".into(), body(json!({"title": "two"})), true, false),
    ])
    .await
    .unwrap();
    assert_eq!(docs.count().await.unwrap(), 2);

    // One bad body rolls the whole batch back.
    let error = docs
        .index_many_raw(vec![
            ("b2".into(), body(json!({"title": "three"})), true, false),
            ("b3".into(), "not json".into(), true, false),
        ])
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Json(_)), "{error}");
    assert_eq!(docs.count().await.unwrap(), 2);

    let tx = db.transaction().await.unwrap();
    let scoped = tx.docs("records").unwrap();
    scoped
        .index_raw("c0".into(), body(json!({"title": "scoped"})), true, true)
        .await
        .unwrap();
    assert_eq!(scoped.count().await.unwrap(), 3);
    tx.finish(false).await.unwrap();
    assert_eq!(docs.count().await.unwrap(), 2);

    let tx = db.transaction().await.unwrap();
    tx.docs("records")
        .unwrap()
        .index_raw("c1".into(), body(json!({"title": "kept"})), true, false)
        .await
        .unwrap();
    tx.finish(true).await.unwrap();
    assert_eq!(docs.count().await.unwrap(), 3);
}

#[tokio::test]
async fn schema_is_created_additively_and_checked() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("released.db");
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "CREATE TABLE __beaver_documents__(
             collection TEXT NOT NULL, item_id TEXT NOT NULL, data TEXT NOT NULL,
             PRIMARY KEY (collection, item_id));
         CREATE VIRTUAL TABLE __beaver_fts_index__ USING fts5(
             collection, item_id, field_path, field_content, tokenize = 'porter');
         CREATE TABLE __beaver_trigrams__(
             collection TEXT NOT NULL, item_id TEXT NOT NULL, trigram TEXT NOT NULL,
             PRIMARY KEY (collection, item_id, trigram));
         CREATE INDEX idx_trigram_lookup ON __beaver_trigrams__ (collection, trigram);
         INSERT INTO __beaver_documents__ VALUES ('records', 'a', '{\"t\":\"alpha\"}');
         PRAGMA user_version = 1;",
    )
    .unwrap();
    raw.close();

    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    let docs = db.docs("records").unwrap();
    assert_eq!(docs.get_raw("a").await.unwrap().body, "{\"t\":\"alpha\"}");
    docs.index_raw("b".into(), body(json!({"t": "beta"})), true, true)
        .await
        .unwrap();
    drop(db);

    // The core's own file reopens, and the released row order survives.
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    assert_eq!(
        db.docs("records")
            .unwrap()
            .snapshot_raw()
            .await
            .unwrap()
            .into_iter()
            .map(|doc| doc.id)
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
}

#[tokio::test]
async fn foreign_document_schema_is_refused() {
    for (script, message) in [
        (
            "CREATE TABLE __beaver_documents__(
                 collection TEXT NOT NULL, item_id TEXT NOT NULL, data BLOB NOT NULL,
                 PRIMARY KEY (collection, item_id));",
            "columns",
        ),
        (
            "CREATE TABLE __beaver_documents__(
                 collection TEXT NOT NULL, item_id TEXT NOT NULL, data TEXT NOT NULL,
                 PRIMARY KEY (collection, item_id DESC));",
            "primary key",
        ),
        (
            "CREATE TABLE __beaver_documents__(
                 collection TEXT NOT NULL, item_id TEXT NOT NULL, data TEXT NOT NULL,
                 PRIMARY KEY (collection, item_id));
             CREATE TRIGGER touch AFTER INSERT ON __beaver_documents__
             BEGIN SELECT 1; END;",
            "triggers",
        ),
    ] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("foreign.db");
        let raw = Connection::open(&path).unwrap();
        raw.execute_batch(script).unwrap();
        raw.close();
        let error = Database::open(path.to_str().unwrap().into())
            .await
            .err()
            .unwrap();
        assert!(
            matches!(error, Error::UnsupportedSchema(ref text) if text.contains(message)),
            "{message}: {error}"
        );
    }
}

#[tokio::test]
async fn a_foreign_fts_or_trigram_shape_is_refused() {
    for (script, message) in [
        (
            "CREATE VIRTUAL TABLE __beaver_fts_index__ USING fts5(
                 collection, item_id, field_path, field_content);",
            "fts index definition",
        ),
        (
            "CREATE VIRTUAL TABLE __beaver_fts_index__ USING fts5(
                 collection, item_id, field_path, field_content, extra,
                 tokenize = 'porter');",
            "fts columns",
        ),
        (
            "CREATE TABLE __beaver_trigrams__(
                 collection TEXT NOT NULL, item_id TEXT NOT NULL, trigram TEXT NOT NULL,
                 PRIMARY KEY (collection, item_id, trigram DESC));",
            "trigram primary key",
        ),
        (
            "CREATE TABLE __beaver_trigrams__(
                 collection TEXT NOT NULL, item_id TEXT NOT NULL, trigram TEXT NOT NULL,
                 PRIMARY KEY (collection, item_id, trigram));
             CREATE INDEX idx_trigram_lookup ON __beaver_trigrams__ (item_id);",
            "lookup index",
        ),
    ] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("foreign.db");
        let raw = Connection::open(&path).unwrap();
        raw.execute_batch(
            "CREATE TABLE __beaver_documents__(
                 collection TEXT NOT NULL, item_id TEXT NOT NULL, data TEXT NOT NULL,
                 PRIMARY KEY (collection, item_id));",
        )
        .unwrap();
        raw.execute_batch(script).unwrap();
        raw.close();
        let error = Database::open(path.to_str().unwrap().into())
            .await
            .err()
            .unwrap();
        assert!(
            matches!(error, Error::UnsupportedSchema(ref text) if text.contains(message)),
            "{message}: {error}"
        );
    }
}

#[tokio::test]
async fn a_writable_open_adds_the_document_tables() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("dict-only.db");
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "CREATE TABLE __beaver_dicts__(
             dict_name TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
             expires_at REAL, PRIMARY KEY(dict_name,key));
         PRAGMA user_version = 1;",
    )
    .unwrap();
    raw.close();
    // A writable open adds the missing tables, so the next one is complete.
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    drop(db);
    let raw = Connection::open(&path).unwrap();
    let count: i64 = raw
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name IN
             ('__beaver_documents__','__beaver_fts_index__','__beaver_trigrams__')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 3);
}
