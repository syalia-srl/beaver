use super::*;
use rusqlite::Connection;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn database() -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    initialize(&connection, true).unwrap();
    connection
}

fn rows(connection: &Connection, name: &str) -> Vec<(String, String, Option<String>, Option<f64>)> {
    let mut statement = connection
        .prepare(
            "SELECT item_key, field, value, value_num FROM __beaver_field_index__
             WHERE kind='log' AND name=? AND field != ? ORDER BY item_key, field",
        )
        .unwrap();
    statement
        .query_map(params![name, ROW_MARKER], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn extract_walks_objects_and_stops_at_non_objects() {
    let item = json!({"a": {"b": 3}, "n": null, "arr": [1]});
    assert_eq!(extract(&item, "a.b"), Some(&json!(3)));
    assert_eq!(extract(&item, "n"), Some(&Value::Null));
    assert_eq!(extract(&item, "a.b.c"), None);
    assert_eq!(extract(&item, "arr.0"), None);
    assert_eq!(extract(&item, "missing"), None);
    assert_eq!(extract(&item, ""), None);
}

#[test]
fn normalize_covers_every_scalar_and_rejects_composites() {
    assert_eq!(normalize(&Value::Null).unwrap(), (None, None));
    assert_eq!(
        normalize(&json!(true)).unwrap(),
        (Some("True".into()), Some(1.0))
    );
    assert_eq!(
        normalize(&json!(false)).unwrap(),
        (Some("False".into()), Some(0.0))
    );
    assert_eq!(
        normalize(&json!(900)).unwrap(),
        (Some("900".into()), Some(900.0))
    );
    assert_eq!(
        normalize(&json!(1.5)).unwrap(),
        (Some("1.5".into()), Some(1.5))
    );
    assert_eq!(
        normalize(&json!("text")).unwrap(),
        (Some("text".into()), None)
    );
    assert!(matches!(normalize(&json!([1])), Err(Error::Invalid(_))));
    assert!(matches!(
        normalize(&json!({"a": 1})),
        Err(Error::Invalid(_))
    ));
    let huge: Value = serde_json::from_str("1e400").unwrap();
    assert!(matches!(normalize(&huge), Err(Error::Invalid(_))));
}

#[test]
fn operators_parse_and_render() {
    for (text, operator, sql) in [
        ("==", Operator::Eq, "="),
        ("!=", Operator::Ne, "!="),
        (">", Operator::Gt, ">"),
        (">=", Operator::Ge, ">="),
        ("<", Operator::Lt, "<"),
        ("<=", Operator::Le, "<="),
    ] {
        assert_eq!(Operator::parse(text).unwrap(), operator);
        assert_eq!(operator.sql(), sql);
    }
    assert!(Operator::parse("LIKE").is_err());
}

#[test]
fn manifest_declare_complete_and_downgrade() {
    let connection = database();
    assert!(manifest(&connection, "log", "audit").unwrap().is_empty());
    declare(&connection, "log", "audit", &["a".into(), "b".into()]).unwrap();
    assert_eq!(
        manifest(&connection, "log", "audit").unwrap(),
        BTreeMap::from([("a".into(), false), ("b".into(), false)])
    );
    mark_complete(&connection, "log", "audit", &["a".into()]).unwrap();
    assert_eq!(
        manifest(&connection, "log", "audit").unwrap(),
        BTreeMap::from([("a".into(), true), ("b".into(), false)])
    );
    declare(&connection, "log", "audit", &["a".into(), "b".into()]).unwrap();
    assert!(manifest(&connection, "log", "audit").unwrap()["a"]);
    downgrade(&connection, "log", "audit").unwrap();
    assert_eq!(
        manifest(&connection, "log", "audit").unwrap(),
        BTreeMap::from([("a".into(), false), ("b".into(), false)])
    );
    assert_eq!(
        declared_fields(&connection, "log", "audit").unwrap(),
        ["a".to_owned(), "b".to_owned()]
    );
}

#[test]
fn build_rows_skips_absent_fields_and_index_item_replaces() {
    let connection = database();
    let item = json!({"a": "x", "n": 2, "missing": null});
    let built = build_rows("log", "audit", "1", &item, &["a".into(), "nope".into()]).unwrap();
    assert_eq!(built.len(), 1);
    assert_eq!(built[0].3, "a");
    assert_eq!(built[0].4.as_deref(), Some("x"));
    assert_eq!(built[0].5, None);

    declare(&connection, "log", "audit", &["a".into()]).unwrap();
    index_item(&connection, "log", "audit", "1", &item, &["a".into()]).unwrap();
    index_item(
        &connection,
        "log",
        "audit",
        "1",
        &json!({"a": "y"}),
        &["a".into()],
    )
    .unwrap();
    assert_eq!(
        rows(&connection, "audit"),
        [("1".into(), "a".into(), Some("y".into()), None)]
    );
    assert_eq!(
        field_indexes(&connection, "log", "audit").unwrap()[0].rows,
        1
    );
    assert_eq!(
        indexed_items(&connection, "log", "audit").unwrap(),
        1,
        "one projected item leaves one coverage marker"
    );

    index_item(&connection, "log", "audit", "1", &json!({}), &["a".into()]).unwrap();
    assert!(rows(&connection, "audit").is_empty());

    index_item(
        &connection,
        "log",
        "audit",
        "2",
        &json!({"a": "z"}),
        &["a".into()],
    )
    .unwrap();
    unindex_item(&connection, "log", "audit", "2").unwrap();
    assert!(rows(&connection, "audit").is_empty());

    index_item(
        &connection,
        "log",
        "audit",
        "3",
        &json!({"a": "z"}),
        &["a".into()],
    )
    .unwrap();
    index_item(
        &connection,
        "log",
        "other",
        "3",
        &json!({"a": "z"}),
        &["a".into()],
    )
    .unwrap();
    clear_index(&connection, "log", "audit").unwrap();
    assert!(rows(&connection, "audit").is_empty());
    assert_eq!(indexed_items(&connection, "log", "audit").unwrap(), 0);
    assert_eq!(rows(&connection, "other").len(), 1);
}

#[test]
fn field_indexes_report_counts_and_completeness() {
    let connection = database();
    declare(&connection, "log", "audit", &["a".into(), "b".into()]).unwrap();
    index_item(
        &connection,
        "log",
        "audit",
        "1",
        &json!({"a": "x", "b": 1}),
        &["a".into(), "b".into()],
    )
    .unwrap();
    mark_complete(&connection, "log", "audit", &["a".into()]).unwrap();
    let indexes = field_indexes(&connection, "log", "audit").unwrap();
    assert_eq!(
        indexes,
        [
            FieldIndex {
                field: "a".into(),
                declared: true,
                complete: true,
                rows: 1
            },
            FieldIndex {
                field: "b".into(),
                declared: true,
                complete: false,
                rows: 1
            },
        ]
    );
}

#[test]
fn sql_values_cover_scalars_and_reject_composites() {
    assert_eq!(sql_value(&Value::Null).unwrap(), SqlValue::Null);
    assert_eq!(sql_value(&json!(true)).unwrap(), SqlValue::Integer(1));
    assert_eq!(sql_value(&json!(7)).unwrap(), SqlValue::Integer(7));
    assert_eq!(sql_value(&json!(1.5)).unwrap(), SqlValue::Real(1.5));
    assert_eq!(sql_value(&json!("x")).unwrap(), SqlValue::Text("x".into()));
    assert!(matches!(sql_value(&json!([1])), Err(Error::Invalid(_))));
    assert!(matches!(
        sql_value(&json!({"a": 1})),
        Err(Error::Invalid(_))
    ));
    let large: Value = serde_json::from_str("18446744073709551615").unwrap();
    assert!(matches!(sql_value(&large), Err(Error::Invalid(_))));

    assert_eq!(numeric(&json!(true)).unwrap(), 1.0);
    assert_eq!(numeric(&json!(2)).unwrap(), 2.0);
    assert!(matches!(numeric(&json!("2")), Err(Error::Invalid(_))));
    let huge: Value = serde_json::from_str("1e400").unwrap();
    assert!(matches!(numeric(&huge), Err(Error::Invalid(_))));
}

#[test]
fn plan_filters_covers_every_operator_and_value_kind() {
    let complete = BTreeMap::from([("field".to_owned(), true)]);
    for operator in [
        Operator::Eq,
        Operator::Ne,
        Operator::Gt,
        Operator::Ge,
        Operator::Lt,
        Operator::Le,
    ] {
        for value in [
            json!("text"),
            json!(1),
            json!(1.5),
            json!(true),
            Value::Null,
        ] {
            let filter = Filter {
                path: "field".into(),
                operator,
                value,
            };
            let (clauses, params, indexed, scanned) = plan_filters(
                "log",
                "audit",
                &[filter],
                &complete,
                "l.timestamp",
                "data",
                "l",
            )
            .unwrap();
            assert_eq!(clauses.len(), 1);
            assert_eq!(indexed, ["field"]);
            assert!(scanned.is_empty());
            if params.is_empty() {
                assert_eq!(clauses[0], "0");
            } else {
                assert!(params.len() >= 4);
            }
        }
    }
    let filter = Filter {
        path: "field".into(),
        operator: Operator::Eq,
        value: json!(1),
    };
    let (_, _, indexed, scanned) = plan_filters(
        "log",
        "audit",
        &[filter],
        &BTreeMap::new(),
        "l.timestamp",
        "data",
        "l",
    )
    .unwrap();
    assert!(indexed.is_empty());
    assert_eq!(scanned, ["field"]);

    let nested = Filter {
        path: "field".into(),
        operator: Operator::Eq,
        value: json!({"not": "scalar"}),
    };
    assert!(
        plan_filters(
            "log",
            "audit",
            &[nested],
            &complete,
            "l.timestamp",
            "data",
            "l"
        )
        .is_err()
    );
}

#[test]
fn initialize_is_idempotent_and_handles_read_mode() {
    let connection = Connection::open_in_memory().unwrap();
    assert!(!initialize(&connection, false).unwrap());
    assert!(initialize(&connection, true).unwrap());
    assert!(initialize(&connection, true).unwrap());
    assert!(initialize(&connection, false).unwrap());
}

#[test]
fn initialize_rejects_incompatible_objects() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch("CREATE VIEW __beaver_field_index__ AS SELECT 1 AS kind")
        .unwrap();
    assert!(matches!(
        initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));

    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch("CREATE TABLE __beaver_field_index__ (kind TEXT)")
        .unwrap();
    assert!(matches!(
        initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));

    let connection = Connection::open_in_memory().unwrap();
    initialize(&connection, true).unwrap();
    connection
        .execute_batch(
            "DROP INDEX idx_field_lookup;
             CREATE INDEX idx_field_lookup ON __beaver_field_index__ (value)",
        )
        .unwrap();
    assert!(matches!(
        initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));

    let connection = Connection::open_in_memory().unwrap();
    initialize(&connection, true).unwrap();
    connection
        .execute_batch("DROP TABLE __beaver_field_index_manifest__")
        .unwrap();
    assert!(!initialize(&connection, false).unwrap());
    assert!(initialize(&connection, true).unwrap());
}

#[test]
fn missing_indexes_are_reported_in_read_mode() {
    let connection = database();
    connection
        .execute_batch("DROP INDEX idx_field_lookup")
        .unwrap();
    assert!(!initialize(&connection, false).unwrap());
    assert!(initialize(&connection, true).unwrap());
}

#[test]
fn numeric_lookup_with_wrong_columns_is_rejected() {
    let connection = database();
    connection
        .execute_batch(
            "DROP INDEX idx_field_lookup_num;
             CREATE INDEX idx_field_lookup_num ON __beaver_field_index__ (value);",
        )
        .unwrap();
    assert!(matches!(
        initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn wrong_primary_key_and_no_primary_key_are_rejected() {
    for ddl in [
        "CREATE TABLE __beaver_field_index__ (
             kind TEXT NOT NULL, name TEXT NOT NULL,
             item_key TEXT NOT NULL, field TEXT NOT NULL,
             value TEXT, value_num REAL,
             PRIMARY KEY (kind, name, item_key)
         )",
        "CREATE TABLE __beaver_field_index__ (
             kind TEXT NOT NULL, name TEXT NOT NULL,
             item_key TEXT NOT NULL, field TEXT NOT NULL,
             value TEXT, value_num REAL
         )",
    ] {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(ddl).unwrap();
        assert!(
            matches!(
                initialize(&connection, true),
                Err(Error::UnsupportedSchema(_))
            ),
            "{ddl}"
        );
    }
}

#[test]
fn manifest_layout_failures_are_rejected() {
    let connection = database();
    connection
        .execute_batch(
            "DROP TABLE __beaver_field_index_manifest__;
             CREATE TABLE __beaver_field_index_manifest__ (kind TEXT);",
        )
        .unwrap();
    assert!(matches!(
        initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));

    let connection = database();
    connection
        .execute_batch(
            "DROP TABLE __beaver_field_index_manifest__;
             CREATE TABLE __beaver_field_index_manifest__ (
                 kind TEXT NOT NULL, name TEXT NOT NULL,
                 field TEXT NOT NULL, complete INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (kind, name)
             );",
        )
        .unwrap();
    assert!(matches!(
        initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn a_table_where_an_index_belongs_is_rejected() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE __beaver_field_index__ (
                 kind TEXT NOT NULL, name TEXT NOT NULL,
                 item_key TEXT NOT NULL, field TEXT NOT NULL,
                 value TEXT, value_num REAL,
                 PRIMARY KEY (kind, name, item_key, field)
             );
             CREATE TABLE idx_field_lookup (kind TEXT);",
        )
        .unwrap();
    assert!(matches!(
        initialize(&connection, true),
        Err(Error::UnsupportedSchema(_))
    ));
}

#[test]
fn downgrade_fields_clears_only_the_named_fields() {
    let connection = database();
    declare(&connection, "log", "audit", &["a".into(), "b".into()]).unwrap();
    mark_complete(&connection, "log", "audit", &["a".into(), "b".into()]).unwrap();
    downgrade_fields(&connection, "log", "audit", &["a".into()]).unwrap();
    assert_eq!(
        manifest(&connection, "log", "audit").unwrap(),
        BTreeMap::from([("a".into(), false), ("b".into(), true)])
    );
}

#[test]
fn normalize_keeps_unsigned_integers_beyond_i64() {
    let value: Value = serde_json::from_str("18446744073709551615").unwrap();
    assert_eq!(
        normalize(&value).unwrap(),
        (
            Some("18446744073709551615".into()),
            Some(u64::MAX as f64)
        )
    );
}

#[test]
fn filter_numbers_outside_the_f64_range_are_rejected() {
    let huge: Value = serde_json::from_str("1e400").unwrap();
    let error = sql_value(&huge).unwrap_err();
    assert!(matches!(error, Error::Invalid(_)));
    assert!(error.to_string().contains("outside the f64 range"));
    let error = numeric(&huge).unwrap_err();
    assert!(error.to_string().contains("outside the f64 range"));
}

#[test]
fn column_probe_propagates_pragma_authorization_error() {
    let mut connection = database();
    connection
        .authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Pragma {
                pragma_name: "table_xinfo",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    let error = initialize(&connection, true).unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
}

#[test]
fn manifest_column_probe_propagates_pragma_authorization_error() {
    let mut connection = database();
    let seen = Arc::new(AtomicUsize::new(0));
    let calls = seen.clone();
    connection
        .authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Pragma {
                pragma_name: "table_xinfo",
                ..
            } => {
                if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    Authorization::Allow
                } else {
                    Authorization::Deny
                }
            }
            _ => Authorization::Allow,
        }))
        .unwrap();
    let error = initialize(&connection, true).unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
    assert!(seen.load(Ordering::Relaxed) >= 2);
}

#[test]
fn indexed_items_propagates_authorization_error() {
    let mut connection = database();
    connection
        .authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Select => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    let error = indexed_items(&connection, "log", "audit").unwrap_err();
    assert!(matches!(error, Error::Sql(_)), "{error}");
}

#[test]
fn numeric_bool_false_and_float_text() {
    assert_eq!(numeric(&json!(false)).unwrap(), 0.0);
    assert_eq!(
        normalize(&json!(1.25)).unwrap(),
        (Some("1.25".into()), Some(1.25))
    );
    assert_eq!(
        normalize(&serde_json::from_str::<Value>("9007199254740993").unwrap()).unwrap(),
        (Some("9007199254740993".into()), Some(9007199254740992.0))
    );
}

#[test]
fn numbers_beyond_the_finite_f64_range_are_rejected() {
    // serde_json keeps the source text, so a huge exponent parses and then
    // fails to become an f64; no non-finite value can reach the projections.
    let value = crate::parse_json("1e999").unwrap();
    assert!(matches!(
        normalize(&value),
        Err(Error::Invalid(message)) if message.contains("outside the f64 range")
    ));
    assert!(matches!(
        sql_value(&value),
        Err(Error::Invalid(message)) if message.contains("outside the f64 range")
    ));
    assert!(matches!(
        numeric(&value),
        Err(Error::Invalid(message)) if message.contains("outside the f64 range")
    ));
}
