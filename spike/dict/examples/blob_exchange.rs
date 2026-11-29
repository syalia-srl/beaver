//! Process entry point used by the cross-client acceptance matrix.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use beaver_dict::{Database, Format, LoadStrategy, parse_json};
use serde_json::json;
use std::{
    env,
    error::Error,
    io::{Cursor, Read, Write},
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args().collect();
    if args.len() != 4 {
        return Err("usage: blob_exchange seed|dump|load|read DATABASE json|jsonl".into());
    }
    let db = Database::open(args[2].clone()).await?;
    let store = db.blob("records")?;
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
            let scoped = tx.blob("records")?;
            scoped.clear().await?;
            for item in values.as_array().ok_or("expected array")? {
                let key = item["key"].as_str().ok_or("expected string key")?;
                let payload = item["data"].as_str().ok_or("expected base64 data")?;
                let data = STANDARD.decode(payload)?;
                let metadata = match item.get("metadata") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(value) => Some(serde_json::to_string(value)?),
                };
                scoped.put_raw(key.into(), data, metadata).await?;
            }
            tx.finish(true).await?;
        }
        "load" => {
            store
                .load(format, LoadStrategy::Overwrite, Cursor::new(input))
                .await?
        }
        "dump" => std::io::stdout().write_all(&store.dump(format, true, Vec::new()).await?)?,
        "read" => {
            let rows = store.snapshot_raw().await?;
            let records = rows
                .into_iter()
                .map(|(key, data, metadata)| {
                    Ok(json!({
                        "key": key,
                        "metadata": match metadata {
                            Some(text) => serde_json::from_str::<serde_json::Value>(&text)?,
                            None => serde_json::Value::Null,
                        },
                        "data": STANDARD.encode(data),
                    }))
                })
                .collect::<Result<Vec<_>, serde_json::Error>>()?;
            serde_json::to_writer(std::io::stdout(), &records)?;
        }
        _ => return Err("unknown operation".into()),
    }
    Ok(())
}
