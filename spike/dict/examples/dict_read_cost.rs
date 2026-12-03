//! Measure point-read components outside the public async path.
use beaver_dict::Database;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

const READ: &str = "SELECT value,expires_at FROM __beaver_dicts__ WHERE dict_name COLLATE BINARY=? AND key COLLATE BINARY=?";
const AUTH: &str = "SELECT value FROM __beaver_dicts__ WHERE dict_name COLLATE BINARY='__security__' AND key COLLATE BINARY=?";

fn report(round: usize, stage: &str, mut times: Vec<u128>, started: Instant) {
    let count = times.len();
    let seconds = started.elapsed().as_secs_f64();
    times.sort_unstable();
    println!(
        "{}",
        json!({"round": round, "stage": stage, "count": count, "seconds": seconds,
               "ops_s": count as f64 / seconds, "p50_ns": times[count.div_ceil(2)-1],
               "p95_ns": times[(count*95).div_ceil(100)-1],
               "p99_ns": times[(count*99).div_ceil(100)-1]})
    );
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let temp = tempfile::tempdir_in(args.next().expect("data directory"))?;
    let count: usize = args.next().expect("operations").parse()?;
    assert!(count > 0);
    let path = temp.path().join("trial.db");
    let db =
        Database::open_with_synchronous(path.to_string_lossy().into_owned(), None, true).await?;
    let d = db.dict("bench");
    let expected = json!({"alive":true});
    d.set("sentinel", expected.clone(), None).await?;
    d.set("ttl", expected.clone(), Some(3600.)).await?;
    let encrypted = db.encrypted_dict("secure", "benchmark-only".into()).await?;
    encrypted.set("sentinel", expected.clone(), None).await?;
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    let journal: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    assert_eq!(journal, "wal");
    assert_eq!(db.synchronous().await?, 2);
    let lease = Arc::new(async_lock::Mutex::new(()));
    let stages = [
        "prepared",
        "cached",
        "prepare",
        "cached-snapshot",
        "cached-auth-snapshot",
        "ttl-clock",
        "lease",
        "executor",
        "public",
        "public-ttl",
        "public-encrypted",
    ];
    println!(
        "{}",
        json!({"sqlite": rusqlite::version(), "journal": journal, "synchronous": 2})
    );
    for round in 1..=4 {
        for stage in if round % 2 == 1 {
            stages
        } else {
            std::array::from_fn(|i| stages[stages.len() - 1 - i])
        } {
            let mut statement = conn.prepare(READ)?;
            let mut samples = Vec::with_capacity(count);
            let started = Instant::now();
            for _ in 0..count {
                let start = Instant::now();
                match stage {
                    "lease" => drop(black_box(lease.try_lock_arc().unwrap())),
                    "executor" => tokio::task::spawn_blocking(|| black_box(())).await?,
                    "ttl-clock" => {
                        black_box(SystemTime::now());
                    }
                    "public" => assert_eq!(d.get("sentinel").await?, expected),
                    "public-ttl" => assert_eq!(d.get("ttl").await?, expected),
                    "public-encrypted" => assert_eq!(encrypted.get("sentinel").await?, expected),
                    _ => {
                        let query = |stmt: &mut rusqlite::Statement<'_>| -> rusqlite::Result<(String, Option<f64>)> {
                            stmt.query_row(params!["bench", "sentinel"], |r| Ok((r.get(0)?, r.get(1)?)))
                        };
                        let (raw, expiry) = match stage {
                            "prepared" => query(&mut statement)?,
                            "cached" => query(&mut *conn.prepare_cached(READ)?)?,
                            "prepare" => query(&mut conn.prepare(READ)?)?,
                            "cached-snapshot" | "cached-auth-snapshot" => {
                                conn.execute_batch("SAVEPOINT profile")?;
                                if stage == "cached-auth-snapshot" {
                                    assert!(!conn.prepare_cached(AUTH)?.exists(["bench"])?);
                                }
                                let row = query(&mut *conn.prepare_cached(READ)?)?;
                                conn.execute_batch("RELEASE profile")?;
                                row
                            }
                            _ => unreachable!(),
                        };
                        assert_eq!(expiry, None);
                        assert_eq!(serde_json::from_str::<Value>(&raw)?, expected);
                    }
                }
                samples.push(start.elapsed().as_nanos());
            }
            report(round, stage, samples, started);
        }
    }
    Ok(())
}
