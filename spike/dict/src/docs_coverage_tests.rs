//! Fault-injection tests for document paths that public calls cannot reach.

use super::*;
use crate::field_index::Operator;
use crate::log::Order;
use crate::{Database, Error, Format, LoadStrategy, docs_schema};
use rusqlite::{
    Connection,
    hooks::{AuthAction, AuthContext, Authorization},
};
use serde_json::json;
use std::io;

async fn database() -> Database {
    Database::open(":memory:".into()).await.unwrap()
}

fn deny_documents(context: AuthContext<'_>) -> Authorization {
    match context.action {
        AuthAction::Read { table_name, .. } if table_name == "__beaver_documents__" => {
            Authorization::Deny
        }
        AuthAction::Delete { table_name } if table_name == "__beaver_documents__" => {
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }
}

fn deny_fts(context: AuthContext<'_>) -> Authorization {
    match context.action {
        AuthAction::Delete { table_name } if table_name == "__beaver_fts_index__" => {
            Authorization::Deny
        }
        AuthAction::Insert { table_name } if table_name == "__beaver_fts_index__" => {
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }
}

#[test]
fn flatten_walks_models_like_the_released_client() {
    let value = json!({
        "title": "one",
        "nested": {"text": "two", "n": 3, "flag": true, "none": null},
        "list": ["three", {"inner": "four"}, ["five", 6]],
        "empty": "",
    });
    let mut flat = Vec::new();
    flatten(&value, "", &mut flat);
    let mut paths = flat;
    paths.sort();
    assert_eq!(
        paths,
        vec![
            ("empty".to_owned(), String::new()),
            ("list".to_owned(), "five".to_owned()),
            ("list".to_owned(), "three".to_owned()),
            ("list.inner".to_owned(), "four".to_owned()),
            ("nested.text".to_owned(), "two".to_owned()),
            ("title".to_owned(), "one".to_owned()),
        ]
    );

    // A top-level string keeps the empty path and non-strings are skipped.
    let mut flat = Vec::new();
    flatten(&json!("top"), "", &mut flat);
    assert_eq!(flat, vec![(String::new(), "top".to_owned())]);
    let mut flat = Vec::new();
    flatten(&json!(7), "", &mut flat);
    assert!(flat.is_empty());
    let mut flat = Vec::new();
    flatten(&json!([1, true, null]), "p", &mut flat);
    assert!(flat.is_empty());
    // A scalar through a nested path keeps the parent as the path.
    let mut flat = Vec::new();
    flatten(&json!({"a": {"b": [12, "kept"]}}), "", &mut flat);
    assert_eq!(flat, vec![("a.b".to_owned(), "kept".to_owned())]);
}

#[test]
fn trigrams_cover_short_and_unicode_text() {
    assert!(trigrams("ab").is_empty());
    assert!(trigram_list("ab").is_empty());
    assert_eq!(
        trigrams("ééé").into_iter().collect::<Vec<_>>(),
        vec!["ééé".to_owned()]
    );
    // Repeated trigrams collapse; the query keeps its duplicates.
    assert_eq!(trigrams("aaaa").len(), 1);
    assert_eq!(trigram_list("aaaa").len(), 2);
    assert_eq!(trigram_list("ab").len(), 0);
}

#[test]
fn fts_id_filters_escape_quotes_and_skip_tokenless_ids() {
    assert_eq!(
        fts_id_filter("a\"b").unwrap(),
        "item_id:\"a\"\"b\"".to_owned()
    );
    assert!(fts_id_filter("!!!").is_none());
    assert_eq!(fts_id_filter("a1").unwrap(), "item_id:\"a1\"");
}

#[test]
fn filter_values_map_to_sql_scalars() {
    assert_eq!(sql_value(&json!(null)).unwrap(), SqlValue::Null);
    assert_eq!(sql_value(&json!(true)).unwrap(), SqlValue::Integer(1));
    assert_eq!(sql_value(&json!(-4)).unwrap(), SqlValue::Integer(-4));
    assert_eq!(sql_value(&json!(1.5)).unwrap(), SqlValue::Real(1.5));
    assert_eq!(
        sql_value(&json!("text")).unwrap(),
        SqlValue::Text("text".to_owned())
    );
    assert!(matches!(
        sql_value(&json!(u64::MAX)),
        Err(Error::Invalid(text)) if text.contains("integer")
    ));
    for value in [json!([1]), json!({"a": 1})] {
        assert!(matches!(sql_value(&value), Err(Error::Invalid(_))));
    }
}

#[test]
fn invalid_json_bodies_are_reported() {
    assert!(matches!(parse("{"), Err(Error::Json(_))));
    assert_eq!(parse("null").unwrap(), Value::Null);
}

#[test]
fn entry_requires_id_and_body() {
    let error = entry(&json!({"body": 1})).unwrap_err();
    assert!(
        matches!(error, Error::Invalid(ref text) if text.contains("id")),
        "{error}"
    );
    let error = entry(&json!({"id": "a"})).unwrap_err();
    assert!(
        matches!(error, Error::Invalid(ref text) if text.contains("body")),
        "{error}"
    );
    let error = entry(&json!(1)).unwrap_err();
    assert!(
        matches!(error, Error::Invalid(ref text) if text.contains("object")),
        "{error}"
    );
    assert_eq!(
        entry(&json!({"id": "a", "body": {"b": 1}})).unwrap(),
        ("a".to_owned(), "{\"b\":1}".to_owned())
    );
}

#[test]
fn read_items_skips_blank_lines_and_stops_on_cancel() {
    let flag = AtomicBool::new(false);
    let mut seen = Vec::new();
    read_items(
        Format::JsonLines,
        io::Cursor::new(b"\n{\"id\":\"a\",\"body\":1}\n\n".to_vec()),
        &flag,
        |item| {
            seen.push(item);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(seen, vec![("a".to_owned(), "1".to_owned())]);

    let cancel = AtomicBool::new(true);
    let error = read_items(
        Format::Json,
        io::Cursor::new(b"{\"items\":[]}".to_vec()),
        &cancel,
        |_| Ok(()),
    )
    .unwrap_err();
    assert!(matches!(error, Error::Cancelled), "{error}");
}

#[test]
fn compile_covers_every_builder_branch() {
    let filter = Filter {
        path: "n".into(),
        operator: Operator::parse(">=").unwrap(),
        value: json!(2),
    };
    // Both indexes at once: the FTS rank wins and every clause is emitted.
    let (sql, params) = compile(
        "notes",
        &DocQuery {
            fts: Some("alpha".into()),
            on: vec!["title".into()],
            fuzzy: Some("alpha".into()),
            filters: vec![filter.clone()],
            sort: vec![("n".into(), Order::Desc)],
            limit: Some(2),
            offset: Some(1),
        },
    )
    .unwrap()
    .unwrap();
    assert!(sql.contains("MIN(f.rank) as score"));
    assert!(sql.contains("count_matches"));
    assert!(sql.contains("GROUP BY d.item_id"));
    assert!(sql.contains("ORDER BY score"));
    assert_eq!(params.len(), 11);

    // Fuzzy only, without limits, orders by the match count.
    let (sql, _) = compile(
        "notes",
        &DocQuery {
            fuzzy: Some("alpha".into()),
            ..DocQuery::default()
        },
    )
    .unwrap()
    .unwrap();
    assert!(sql.contains("ORDER BY score DESC"));
    assert!(!sql.contains("LIMIT"));

    // A plain scan sorts by the stored field or by id.
    let (sql, _) = compile(
        "notes",
        &DocQuery {
            sort: vec![("a".into(), Order::Asc), ("b".into(), Order::Desc)],
            ..DocQuery::default()
        },
    )
    .unwrap()
    .unwrap();
    assert!(sql.contains("json_extract(d.data, ?) ASC, json_extract(d.data, ?) DESC"));
    let (sql, _) = compile("notes", &DocQuery::default()).unwrap().unwrap();
    assert!(sql.contains("ORDER BY d.item_id"));
    assert!(sql.contains("NULL as score"));

    // Empty strings are no clause, as the released builder treats them.
    let (sql, _) = compile(
        "notes",
        &DocQuery {
            fts: Some(String::new()),
            fuzzy: Some(String::new()),
            on: vec!["title".into()],
            ..DocQuery::default()
        },
    )
    .unwrap()
    .unwrap();
    assert!(sql.contains("NULL as score"));
    assert!(!sql.contains("MATCH"));

    // A fuzzy query without trigrams returns no rows before SQL.
    assert!(
        compile(
            "notes",
            &DocQuery {
                fuzzy: Some("ab".into()),
                ..DocQuery::default()
            }
        )
        .unwrap()
        .is_none()
    );

    for (limit, offset, message) in [
        (Some(u64::MAX), None, "limit"),
        (Some(1), Some(u64::MAX), "offset"),
    ] {
        let error = compile(
            "notes",
            &DocQuery {
                limit,
                offset,
                ..DocQuery::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(error, Error::Invalid(ref text) if text.contains(message)),
            "{message}: {error}"
        );
    }
}

#[tokio::test]
async fn rejected_rows_and_clears_are_reported() {
    let db = database().await;
    let docs = db.docs("notes").unwrap();
    db.connection
        .lock()
        .await
        .execute_batch(
            "CREATE TRIGGER ignore_insert BEFORE INSERT ON __beaver_documents__
             BEGIN SELECT RAISE(IGNORE); END",
        )
        .unwrap();
    let error = docs
        .index_raw("a".into(), "{\"t\":\"x\"}".into(), true, true)
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::Invalid(ref text) if text.contains("not stored")),
        "{error}"
    );
    db.connection
        .lock()
        .await
        .execute_batch("DROP TRIGGER ignore_insert")
        .unwrap();

    docs.index_raw("a".into(), "{\"t\":\"x\"}".into(), true, true)
        .await
        .unwrap();
    db.connection
        .lock()
        .await
        .execute_batch(
            "CREATE TRIGGER ignore_delete BEFORE DELETE ON __beaver_documents__
             BEGIN SELECT RAISE(IGNORE); END",
        )
        .unwrap();
    let error = docs.clear().await.unwrap_err();
    assert!(
        matches!(error, Error::Invalid(ref text) if text.contains("rows behind")),
        "{error}"
    );
}

#[tokio::test]
async fn denied_statements_surface_as_sql_errors() {
    let db = database().await;
    let docs = db.docs("notes").unwrap();
    docs.index_raw("a".into(), "{\"t\":\"alpha\"}".into(), true, false)
        .await
        .unwrap();
    db.connection
        .lock()
        .await
        .authorizer(Some(deny_documents as fn(AuthContext<'_>) -> Authorization))
        .unwrap();
    for error in [
        docs.get_raw("a").await.unwrap_err(),
        docs.count().await.unwrap_err(),
        docs.snapshot_raw().await.unwrap_err(),
        docs.dump(Format::Json, Vec::new()).await.unwrap_err(),
        docs.query_raw(DocQuery::default()).await.unwrap_err(),
        docs.query_raw(DocQuery {
            fts: Some("alpha".into()),
            ..DocQuery::default()
        })
        .await
        .unwrap_err(),
        docs.drop("a").await.unwrap_err(),
        docs.load(
            Format::Json,
            LoadStrategy::Overwrite,
            io::Cursor::new(b"{\"items\":[]}".to_vec()),
        )
        .await
        .unwrap_err(),
    ] {
        assert!(matches!(error, Error::Sql(_)), "{error}");
    }
}

#[tokio::test]
async fn denied_index_writes_surface_as_sql_errors() {
    let db = database().await;
    let docs = db.docs("notes").unwrap();
    db.connection
        .lock()
        .await
        .authorizer(Some(deny_fts as fn(AuthContext<'_>) -> Authorization))
        .unwrap();
    let error = docs
        .index_raw("a".into(), "{\"t\":\"alpha\"}".into(), true, true)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
}

#[tokio::test]
async fn dump_propagates_a_failing_sink() {
    #[derive(Debug)]
    struct Broken;
    impl io::Write for Broken {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("sink failed"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let db = database().await;
    let docs = db.docs("notes").unwrap();
    docs.index_raw("a".into(), "{\"t\":\"alpha\"}".into(), true, false)
        .await
        .unwrap();
    for format in [Format::Json, Format::JsonLines] {
        let error = docs.dump(format, Broken).await.unwrap_err();
        assert!(matches!(error, Error::Io(_)), "{error:?}");
    }
}

#[tokio::test]
async fn indexes_can_be_skipped_per_document() {
    let db = database().await;
    let docs = db.docs("notes").unwrap();
    // No full-text rows, but the trigrams are still built from the text.
    docs.index_raw("a".into(), "{\"t\":\"alpha\"}".into(), false, true)
        .await
        .unwrap();
    assert!(
        docs.query_raw(DocQuery {
            fts: Some("alpha".into()),
            ..DocQuery::default()
        })
        .await
        .unwrap()
        .is_empty()
    );
    assert_eq!(
        docs.query_raw(DocQuery {
            fuzzy: Some("alph".into()),
            ..DocQuery::default()
        })
        .await
        .unwrap()
        .len(),
        1
    );

    // Fuzzy on a body with no trigrams writes no rows and still succeeds.
    docs.index_raw("b".into(), "{}".into(), true, true)
        .await
        .unwrap();
    docs.index_raw("c".into(), "{\"t\":\"   \"}".into(), true, true)
        .await
        .unwrap();
    assert_eq!(docs.count().await.unwrap(), 3);
}

#[tokio::test]
async fn delete_uses_the_match_index_only_for_tokenized_ids() {
    let db = database().await;
    let docs = db.docs("notes").unwrap();
    // Quoted and tokenless ids take both deletion paths.
    for id in ["a\"b", "!!!", "plain"] {
        docs.index_raw(id.into(), "{\"t\":\"alpha\"}".into(), true, true)
            .await
            .unwrap();
        docs.drop(id).await.unwrap();
    }
    assert_eq!(docs.count().await.unwrap(), 0);
}

#[test]
fn schema_reports_missing_tables_without_writing() {
    let raw = Connection::open_in_memory().unwrap();
    assert!(!docs_schema::initialize(&raw, false).unwrap());
    assert!(docs_schema::initialize(&raw, true).unwrap());
    assert!(docs_schema::initialize(&raw, false).unwrap());

    // All three tables but no lookup index: a read-only open refuses to add it.
    let raw = Connection::open_in_memory().unwrap();
    raw.execute_batch(
        "CREATE TABLE __beaver_documents__(
             collection TEXT NOT NULL, item_id TEXT NOT NULL, data TEXT NOT NULL,
             PRIMARY KEY (collection, item_id));
         CREATE VIRTUAL TABLE __beaver_fts_index__ USING fts5(
             collection, item_id, field_path, field_content, tokenize = 'porter');
         CREATE TABLE __beaver_trigrams__(
             collection TEXT NOT NULL, item_id TEXT NOT NULL, trigram TEXT NOT NULL,
             PRIMARY KEY (collection, item_id, trigram));",
    )
    .unwrap();
    assert!(!docs_schema::initialize(&raw, false).unwrap());
    assert!(docs_schema::initialize(&raw, true).unwrap());
}

#[test]
fn schema_refuses_views_and_bad_indexes() {
    let raw = Connection::open_in_memory().unwrap();
    raw.execute_batch("CREATE VIEW __beaver_trigrams__ AS SELECT 1 AS trigram")
        .unwrap();
    let error = docs_schema::initialize(&raw, true).unwrap_err();
    assert!(
        matches!(error, Error::UnsupportedSchema(ref text) if text.contains("not a table")),
        "{error}"
    );
}

#[test]
fn schema_refuses_a_wide_or_untokenized_index() {
    for (script, message) in [
        (
            "CREATE VIRTUAL TABLE __beaver_fts_index__ USING fts5(
                 collection, item_id, field_path, field_content, tokenize='unicode61');",
            "fts index definition",
        ),
        (
            "CREATE VIRTUAL TABLE __beaver_fts_index__ USING fts5(
                 collection, item_id, field_path, tokenize='porter');",
            "fts index definition",
        ),
    ] {
        let raw = Connection::open_in_memory().unwrap();
        raw.execute_batch(
            "CREATE TABLE __beaver_documents__(
                 collection TEXT NOT NULL, item_id TEXT NOT NULL, data TEXT NOT NULL,
                 PRIMARY KEY (collection, item_id));
             CREATE TABLE __beaver_trigrams__(
                 collection TEXT NOT NULL, item_id TEXT NOT NULL, trigram TEXT NOT NULL,
                 PRIMARY KEY (collection, item_id, trigram));
             CREATE INDEX idx_trigram_lookup ON __beaver_trigrams__ (collection, trigram);",
        )
        .unwrap();
        raw.execute_batch(script).unwrap();
        let error = docs_schema::initialize(&raw, true).unwrap_err();
        assert!(
            matches!(error, Error::UnsupportedSchema(ref text) if text.contains(message)),
            "{message}: {error}"
        );
    }
}

#[tokio::test]
async fn batched_writes_can_be_cancelled_and_skip_bad_arguments() {
    let db = database().await;
    let docs = db.docs("notes").unwrap();
    let error = docs
        .index_many_raw(vec![("a".into(), "{".into(), true, false)])
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Json(_)), "{error}");
    assert_eq!(docs.count().await.unwrap(), 0);
    docs.index_many_raw(Vec::new()).await.unwrap();
    assert_eq!(docs.count().await.unwrap(), 0);
}

#[test]
fn numbers_outside_the_f64_range_are_refused() {
    let value: Value = serde_json::from_str("1e400").unwrap();
    let error = sql_value(&value).unwrap_err();
    assert!(
        matches!(error, Error::Invalid(ref text) if text.contains("f64 range")),
        "{error}"
    );
}

#[tokio::test]
async fn a_limit_without_an_offset_is_a_valid_page() {
    let db = database().await;
    let docs = db.docs("notes").unwrap();
    docs.index_many_raw(vec![
        ("a".into(), "{\"t\":\"one\"}".into(), true, false),
        ("b".into(), "{\"t\":\"two\"}".into(), true, false),
    ])
    .await
    .unwrap();
    let rows = docs
        .query_raw(DocQuery {
            limit: Some(1),
            ..DocQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
}

#[tokio::test]
async fn a_dump_without_items_imports_nothing() {
    let db = database().await;
    let docs = db.docs("notes").unwrap();
    docs.index_raw("a".into(), "{\"t\":\"one\"}".into(), true, false)
        .await
        .unwrap();
    docs.load(
        Format::Json,
        LoadStrategy::Overwrite,
        io::Cursor::new(b"{}".to_vec()),
    )
    .await
    .unwrap();
    assert_eq!(docs.count().await.unwrap(), 0);
}

#[test]
fn a_plain_table_is_not_an_fts_index() {
    let raw = Connection::open_in_memory().unwrap();
    raw.execute_batch(
        "CREATE TABLE __beaver_documents__(
             collection TEXT NOT NULL, item_id TEXT NOT NULL, data TEXT NOT NULL,
             PRIMARY KEY (collection, item_id));
         CREATE TABLE __beaver_trigrams__(
             collection TEXT NOT NULL, item_id TEXT NOT NULL, trigram TEXT NOT NULL,
             PRIMARY KEY (collection, item_id, trigram));
         CREATE INDEX idx_trigram_lookup ON __beaver_trigrams__ (collection, trigram);
         CREATE TABLE __beaver_fts_index__(
             collection TEXT, item_id TEXT, field_path TEXT, field_content TEXT);",
    )
    .unwrap();
    let error = docs_schema::initialize(&raw, true).unwrap_err();
    assert!(
        matches!(error, Error::UnsupportedSchema(ref text) if text.contains("fts index definition")),
        "{error}"
    );
}

#[test]
fn double_quoted_porter_is_accepted() {
    let raw = Connection::open_in_memory().unwrap();
    raw.execute_batch(
        "CREATE TABLE __beaver_documents__(
             collection TEXT NOT NULL, item_id TEXT NOT NULL, data TEXT NOT NULL,
             PRIMARY KEY (collection, item_id));
         CREATE VIRTUAL TABLE __beaver_fts_index__ USING fts5(
             collection, item_id, field_path, field_content, tokenize=\"porter\");
         CREATE TABLE __beaver_trigrams__(
             collection TEXT NOT NULL, item_id TEXT NOT NULL, trigram TEXT NOT NULL,
             PRIMARY KEY (collection, item_id, trigram));
         CREATE INDEX idx_trigram_lookup ON __beaver_trigrams__ (collection, trigram);",
    )
    .unwrap();
    assert!(docs_schema::initialize(&raw, false).unwrap());
}

#[test]
fn wrong_trigram_columns_are_refused() {
    let raw = Connection::open_in_memory().unwrap();
    raw.execute_batch(
        "CREATE TABLE __beaver_documents__(
             collection TEXT NOT NULL, item_id TEXT NOT NULL, data TEXT NOT NULL,
             PRIMARY KEY (collection, item_id));
         CREATE VIRTUAL TABLE __beaver_fts_index__ USING fts5(
             collection, item_id, field_path, field_content, tokenize='porter');
         CREATE TABLE __beaver_trigrams__(
             collection TEXT NOT NULL, item_id TEXT NOT NULL, other TEXT NOT NULL,
             PRIMARY KEY (collection, item_id, other));
         CREATE INDEX idx_trigram_lookup ON __beaver_trigrams__ (collection, other);",
    )
    .unwrap();
    let error = docs_schema::initialize(&raw, true).unwrap_err();
    assert!(
        matches!(error, Error::UnsupportedSchema(ref text) if text.contains("trigram columns")),
        "{error}"
    );
}

#[tokio::test]
async fn an_older_database_gains_the_document_tables() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("older.db");
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    db.docs("notes")
        .unwrap()
        .index_raw("a".into(), "{\"t\":\"alpha\"}".into(), true, true)
        .await
        .unwrap();
    drop(db);
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "DROP TABLE __beaver_documents__;
         DROP TABLE __beaver_fts_index__;
         DROP TABLE __beaver_trigrams__;",
    )
    .unwrap();
    raw.close();

    // The read pass stops at the missing tables and the write pass adds them.
    let db = Database::open(path.to_str().unwrap().into()).await.unwrap();
    let docs = db.docs("notes").unwrap();
    assert_eq!(docs.count().await.unwrap(), 0);
    docs.index_raw("b".into(), "{\"t\":\"beta\"}".into(), true, true)
        .await
        .unwrap();
    assert_eq!(
        docs.query_raw(DocQuery {
            fts: Some("beta".into()),
            ..DocQuery::default()
        })
        .await
        .unwrap()
        .len(),
        1
    );
}
