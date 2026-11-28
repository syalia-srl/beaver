//! Compare the public async dictionary to SQLite's prepared-statement path.
use beaver_dict::Database;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{env, error::Error, path::Path, time::Instant};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args().collect();
    if args.len() != 3 {
        return Err("usage: dict_latency DIRECTORY OPERATIONS".into());
    }
    let parent = Path::new(&args[1]);
    let n: usize = args[2].parse()?;
    if n == 0 {
        return Err("operations must be positive".into());
    }
    for round in 1..=3 {
        let backends = if round % 2 == 0 {
            ["rust", "sqlite"]
        } else {
            ["sqlite", "rust"]
        };
        for backend in backends {
            let temp = tempfile::tempdir_in(parent)?;
            let file = temp.path().join("bench.db");
            let db = Database::open(file.to_string_lossy().into_owned()).await?;
            let d = db.dict("bench");
            d.set("sentinel", json!({"alive":true}), None).await?;
            let sql = Connection::open(&file)?;
            let mode: String = sql.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
            let sync: i64 = sql.pragma_query_value(None, "synchronous", |r| r.get(0))?;
            for op in ["write", "read"] {
                let mut write=sql.prepare("INSERT OR REPLACE INTO __beaver_dicts__ (dict_name,key,value,expires_at) VALUES ('bench',?,?,NULL)")?;
                let mut read = sql.prepare(
                    "SELECT value FROM __beaver_dicts__ WHERE dict_name='bench' AND key='sentinel'",
                )?;
                let mut times = Vec::with_capacity(n);
                let start = Instant::now();
                for i in 0..n {
                    let before = Instant::now();
                    match (backend, op) {
                        ("rust", "write") => d.set(&format!("w{i}"), json!(i), None).await?,
                        ("rust", "read") => {
                            assert_eq!(d.get("sentinel").await?, json!({"alive":true}))
                        }
                        ("sqlite", "write") => {
                            write.execute(params![format!("w{i}"), json!(i).to_string()])?;
                        }
                        ("sqlite", "read") => {
                            let raw: String = read.query_row([], |r| r.get(0))?;
                            assert_eq!(serde_json::from_str::<Value>(&raw)?, json!({"alive":true}));
                        }
                        _ => unreachable!(),
                    }
                    times.push(before.elapsed().as_secs_f64() * 1e6);
                }
                let rate = n as f64 / start.elapsed().as_secs_f64();
                times.sort_by(f64::total_cmp);
                println!(
                    "{}",
                    json!({"round":round,"backend":backend,"op":op,"ops_s":rate.round(),"p50_us":times[(n-1)/2],"p95_us":times[(95*n).div_ceil(100)-1],"journal":mode,"raw_synchronous":sync})
                );
            }
            assert_eq!(d.count().await?, n as u64 + 1);
        }
    }
    Ok(())
}
