//! Channel throughput on one SQLite file.
//!
//! Run from `spike/dict`:
//!
//!     cargo run --release --locked --example channel_bench -- /tmp/channel-bench.db
//!
//! Every publish is its own committed transaction, the cost a caller pays in
//! 2.5. The listener case publishes with a subscriber registered and reads the
//! stream back, so the number covers the table write, the poll and the
//! fan-out.

use beaver_dict::Database;
use serde_json::{Value, json};
use std::time::Instant;

const PUBLISHES: usize = 10_000;
const LISTENED: usize = 1_000;
const CHANNELS: usize = 8;
const PER_CHANNEL: usize = 1_000;

fn percentile(mut values: Vec<f64>, fraction: f64) -> f64 {
    values.sort_by(|left, right| left.total_cmp(right));
    let index = ((values.len() - 1) as f64 * fraction).round() as usize;
    values[index]
}

async fn publish_case(db: &Database, payload: &Value) -> Value {
    let channel = db.channel("bench").unwrap();
    let mut samples = Vec::with_capacity(PUBLISHES);
    let start = Instant::now();
    for _ in 0..PUBLISHES {
        let step = Instant::now();
        channel.publish(payload).await.unwrap();
        samples.push(step.elapsed().as_secs_f64() * 1_000.0);
    }
    let elapsed = start.elapsed().as_secs_f64();
    json!({
        "case": "publish_one_channel",
        "operations": PUBLISHES,
        "seconds": elapsed,
        "per_second": PUBLISHES as f64 / elapsed,
        "p50_ms": percentile(samples.clone(), 0.50),
        "p95_ms": percentile(samples, 0.95),
        "rows": channel.count().await.unwrap(),
    })
}

async fn concurrent_case(db: &Database, payload: &Value) -> Value {
    let start = Instant::now();
    let mut tasks = Vec::new();
    for index in 0..CHANNELS {
        let db = db.clone();
        let payload = payload.clone();
        tasks.push(tokio::spawn(async move {
            let channel = db.channel(&format!("fan-{index}")).unwrap();
            for _ in 0..PER_CHANNEL {
                channel.publish(&payload).await.unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let elapsed = start.elapsed().as_secs_f64();
    json!({
        "case": "publish_eight_channels",
        "operations": CHANNELS * PER_CHANNEL,
        "seconds": elapsed,
        "per_second": (CHANNELS * PER_CHANNEL) as f64 / elapsed,
    })
}

async fn read_case(db: &Database) -> Value {
    let channel = db.channel("bench").unwrap();
    let start = Instant::now();
    let history = channel.history(100).await.unwrap();
    let history_seconds = start.elapsed().as_secs_f64();
    let start = Instant::now();
    let count = channel.count().await.unwrap();
    let count_seconds = start.elapsed().as_secs_f64();
    json!({
        "case": "history_and_count",
        "rows": count,
        "history_100_ms": history_seconds * 1_000.0,
        "history_100_len": history.len(),
        "count_ms": count_seconds * 1_000.0,
    })
}

async fn listen_case(db: &Database) -> Value {
    let channel = db.channel("live").unwrap();
    let subscription = channel.listen().await.unwrap();
    let start = Instant::now();
    for index in 0..LISTENED {
        channel.publish(&json!(index)).await.unwrap();
    }
    let published = start.elapsed().as_secs_f64();
    for _ in 0..LISTENED {
        subscription.next().await.unwrap();
    }
    let elapsed = start.elapsed().as_secs_f64();
    json!({
        "case": "publish_and_listen",
        "messages": LISTENED,
        "publish_seconds": published,
        "deliver_seconds": elapsed - published,
        "end_to_end_seconds": elapsed,
        "per_second": LISTENED as f64 / elapsed,
    })
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "channel-bench.db".into());
    let _ = std::fs::remove_file(&path);
    let db = Database::open(path.clone()).await.unwrap();
    let payload = json!({"actor": "bench", "kind": "event", "value": 42});

    for record in [
        publish_case(&db, &payload).await,
        concurrent_case(&db, &payload).await,
        read_case(&db).await,
        listen_case(&db).await,
    ] {
        println!("{record}");
    }
    println!(
        "{}",
        json!({
            "case": "artifacts",
            "path": path,
            "integrity": integrity(&path),
            "sqlite": sqlite_version(),
        })
    );
}

fn integrity(path: &str) -> String {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap()
}

fn sqlite_version() -> String {
    rusqlite::Connection::open_in_memory()
        .unwrap()
        .query_row("SELECT sqlite_version()", [], |row| row.get(0))
        .unwrap()
}
