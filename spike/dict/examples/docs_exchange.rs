//! Process entry point used by the cross-client acceptance matrix.
use beaver_dict::{Database, DocQuery, Format, LoadStrategy, parse_json};
use serde_json::{Value, json};
use std::{
    env,
    error::Error,
    io::{Cursor, Read, Write},
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args().collect();
    if args.len() != 4 {
        return Err("usage: docs_exchange seed|dump|load|read DATABASE json|jsonl".into());
    }
    let db = Database::open(args[2].clone()).await?;
    let docs = db.docs("records")?;
    let format = match args[3].as_str() {
        "json" => Format::Json,
        "jsonl" => Format::JsonLines,
        _ => return Err("unknown format".into()),
    };
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input)?;
    match args[1].as_str() {
        "seed" => {
            let values = parse_json(std::str::from_utf8(&input)?)?;
            let tx = db.transaction().await?;
            let scoped = tx.docs("records")?;
            scoped.clear().await?;
            for item in values.as_array().ok_or("expected array")? {
                let id = item["id"].as_str().ok_or("expected string id")?;
                let body = serde_json::to_string(&item["body"])?;
                let fts = item.get("fts").and_then(Value::as_bool).unwrap_or(true);
                let fuzzy = item.get("fuzzy").and_then(Value::as_bool).unwrap_or(false);
                scoped.index_raw(id.into(), body, fts, fuzzy).await?;
            }
            tx.finish(true).await?;
        }
        "load" => {
            docs.load(format, LoadStrategy::Overwrite, Cursor::new(input))
                .await?
        }
        "dump" => std::io::stdout().write_all(&docs.dump(format, Vec::new()).await?)?,
        "read" => {
            let documents = docs.snapshot_raw().await?;
            let documents = documents
                .into_iter()
                .map(|doc| {
                    Ok(json!({
                        "id": doc.id,
                        "body": serde_json::from_str::<Value>(&doc.body)?,
                    }))
                })
                .collect::<Result<Vec<_>, serde_json::Error>>()?;
            let fts = hits(&docs, Some("alpha"), None).await?;
            let fuzzy = hits(&docs, None, Some("alphi")).await?;
            serde_json::to_writer(
                std::io::stdout(),
                &json!({"documents": documents, "fts": fts, "fuzzy": fuzzy}),
            )?;
        }
        "query" => {
            let spec = parse_json(std::str::from_utf8(&input)?)?;
            let filters = spec
                .get("filters")
                .and_then(Value::as_array)
                .map(|filters| {
                    filters
                        .iter()
                        .map(|filter| {
                            Ok(beaver_dict::Filter {
                                path: filter["path"].as_str().ok_or("filter path")?.into(),
                                operator: beaver_dict::Operator::parse(
                                    filter["operator"].as_str().ok_or("filter operator")?,
                                )?,
                                value: filter["value"].clone(),
                            })
                        })
                        .collect::<Result<Vec<_>, Box<dyn Error>>>()
                })
                .transpose()?
                .unwrap_or_default();
            let sort = spec
                .get("sort")
                .and_then(Value::as_array)
                .map(|sort| {
                    sort.iter()
                        .map(|pair| {
                            Ok((
                                pair[0].as_str().ok_or("sort field")?.to_owned(),
                                beaver_dict::Order::parse(pair[1].as_str().ok_or("sort order")?)?,
                            ))
                        })
                        .collect::<Result<Vec<_>, Box<dyn Error>>>()
                })
                .transpose()?
                .unwrap_or_default();
            let rows = docs
                .query_raw(DocQuery {
                    fts: spec.get("fts").and_then(Value::as_str).map(str::to_owned),
                    on: spec
                        .get("on")
                        .and_then(Value::as_array)
                        .map(|on| {
                            on.iter()
                                .filter_map(|field| field.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default(),
                    fuzzy: spec.get("fuzzy").and_then(Value::as_str).map(str::to_owned),
                    filters,
                    sort,
                    limit: spec.get("limit").and_then(Value::as_i64),
                    offset: spec.get("offset").and_then(Value::as_i64),
                })
                .await?;
            let rows = rows
                .into_iter()
                .map(|row| json!([row.id, row.score]))
                .collect::<Vec<_>>();
            serde_json::to_writer(std::io::stdout(), &rows)?;
        }
        _ => return Err("unknown operation".into()),
    }
    Ok(())
}

async fn hits(
    docs: &beaver_dict::Docs,
    fts: Option<&str>,
    fuzzy: Option<&str>,
) -> Result<Vec<Value>, Box<dyn Error>> {
    let rows = docs
        .query_raw(DocQuery {
            fts: fts.map(str::to_owned),
            fuzzy: fuzzy.map(str::to_owned),
            ..DocQuery::default()
        })
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| json!([row.id, row.score]))
        .collect())
}
