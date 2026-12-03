//! Public Rust consumer of the installed-clients document query fixture.
use beaver_dict::{Database, DocQuery, Error, Filter, Operator, Order};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Fixture {
    rows: BTreeMap<String, Value>,
    queries: BTreeMap<String, Query>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Query {
    fts: Option<String>,
    on: Vec<String>,
    fuzzy: Option<String>,
    filters: Vec<(String, String, Value)>,
    sort: Vec<(String, String)>,
    limit: Option<i64>,
    offset: Option<i64>,
    error: Option<String>,
}

#[tokio::main]
async fn main() {
    let path = std::env::args().nth(1).expect("database path");
    let fixture: Fixture = serde_json::from_str(include_str!("../tests/document_queries.json"))
        .expect("document query fixture");
    {
        let db = Database::open(path.clone()).await.unwrap();
        let docs = db.docs("notes").unwrap();
        for (id, body) in fixture.rows {
            docs.index_raw(id, body.to_string(), true, true)
                .await
                .unwrap();
        }
    }
    let db = Database::open(path).await.unwrap();
    let docs = db.docs("notes").unwrap();
    let mut output = BTreeMap::new();
    for (name, query) in fixture.queries {
        let result = docs
            .query_raw(DocQuery {
                fts: query.fts,
                on: query.on,
                fuzzy: query.fuzzy,
                filters: query
                    .filters
                    .into_iter()
                    .map(|(path, operator, value)| Filter {
                        path,
                        operator: Operator::parse(&operator).unwrap(),
                        value,
                    })
                    .collect(),
                sort: query
                    .sort
                    .into_iter()
                    .map(|(field, order)| (field, Order::parse(&order).unwrap()))
                    .collect(),
                limit: query.limit,
                offset: query.offset,
            })
            .await;
        let value = if let Some(expected) = query.error {
            let kind = match result {
                Err(Error::Invalid(_)) => "fts",
                Err(Error::Sql(_)) => "sqlite",
                other => panic!("expected query error, got {other:?}"),
            };
            assert_eq!(kind, expected);
            json!({"error": kind})
        } else {
            json!(result.unwrap().into_iter().map(|row| json!({
                "document": {"id": row.id, "body": serde_json::from_str::<Value>(&row.body).unwrap()},
                "score": row.score,
            })).collect::<Vec<_>>())
        };
        output.insert(name, value);
    }
    println!("{}", serde_json::to_string(&output).unwrap());
}
