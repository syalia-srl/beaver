//! Rust worker for the mixed-process acceptance test.
use beaver_dict::Database;
use serde_json::json;
use std::io::{BufRead, Write};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    if args.len() != 5 {
        return Err("usage: list_peer DATABASE push|deque OWNER COUNT".into());
    }
    let count: u64 = args[4].parse()?;
    let db = Database::open(args[1].clone()).await?;
    let list = db.list("racing clients");
    println!("ready");
    std::io::stdout().flush()?;
    let mut start = String::new();
    std::io::stdin().lock().read_line(&mut start)?;
    if start.trim() != "start" {
        return Err("barrier closed".into());
    }
    let mut removed = Vec::new();
    for i in 0..count {
        match args[2].as_str() {
            "push" => list.push(json!([&args[3], i])).await?,
            "deque" => removed.push(list.deque().await?.ok_or("missing row")?),
            _ => return Err("unknown operation".into()),
        }
    }
    println!("{}", serde_json::to_string(&removed)?);
    Ok(())
}
