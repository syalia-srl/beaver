//! Process entry point used by the cross-client acceptance matrix.
use beaver_dict::LogRange;
use beaver_dict::{Database, Format, LoadStrategy, parse_json};
use std::{
    env,
    error::Error,
    io::{Cursor, Read, Write},
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args().collect();
    if args.len() != 4 {
        return Err("usage: log_exchange seed|dump|load|read DATABASE json|jsonl".into());
    }
    let db = Database::open(args[2].clone()).await?;
    let log = db.log("records")?;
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
            let scoped = tx.log("records")?;
            scoped.clear().await?;
            for item in values.as_array().ok_or("expected array")? {
                let timestamp = item["timestamp"]
                    .as_f64()
                    .ok_or("expected numeric timestamp")?;
                scoped
                    .append_at(item["data"].clone(), Some(timestamp))
                    .await?;
            }
            tx.finish(true).await?;
        }
        "load" => {
            log.load(format, LoadStrategy::Overwrite, Cursor::new(input))
                .await?
        }
        "dump" => std::io::stdout().write_all(&log.dump(format, Vec::new()).await?)?,
        "read" => serde_json::to_writer(std::io::stdout(), &log.range(LogRange::default()).await?)?,
        _ => return Err("unknown operation".into()),
    }
    Ok(())
}
