//! Event throughput on one SQLite file.
//!
//! Run from `spike/dict` with the release profile:
//!
//!     cargo run --release --locked --example events_bench -- /tmp/events-bench.db
//!
//! `emit` is one committed channel row, the cost a caller pays in 2.5.
//! `publish_and_listen` publishes with a subscriber registered and reads the
//! stream back, so the number covers the table write, the same-process wake and
//! the envelope parse. The fan-out case registers three streams.

use beaver_dict::Database;
use serde_json::{Value, json};
use std::time::Instant;

const EMITS: usize = 10_000;
const LIVE: usize = 1_000;
const STREAMS: usize = 3;

fn envelope(index: usize) -> String {
    json!({
        "id": format!("bench-{index}"),
        "event": "tick",
        "payload": {"actor": "bench", "kind": "event", "value": index},
        "timestamp": 1.0,
    })
    .to_string()
}

fn percentile(mut values: Vec<f64>, fraction: f64) -> f64 {
    values.sort_by(|left, right| left.total_cmp(right));
    let index = ((values.len() - 1) as f64 * fraction).round() as usize;
    values[index]
}

fn commit() -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .and_then(|output| {
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        })
        .unwrap_or_else(|| "unknown".into())
}

async fn emit_case(db: &Database) -> Value {
    let events = db.events("bench").unwrap();
    let mut samples = Vec::with_capacity(EMITS);
    let start = Instant::now();
    for index in 0..EMITS {
        let step = Instant::now();
        events.emit_raw(&envelope(index)).await.unwrap();
        samples.push(step.elapsed().as_secs_f64() * 1_000.0);
    }
    let elapsed = start.elapsed().as_secs_f64();
    json!({
        "case": "emit_one_bus",
        "operations": EMITS,
        "seconds": elapsed,
        "per_second": EMITS as f64 / elapsed,
        "p50_ms": percentile(samples.clone(), 0.50),
        "p95_ms": percentile(samples, 0.95),
        "rows": events.channel().history(1).await.unwrap().len(),
    })
}

async fn live_case(db: &Database) -> Value {
    let events = db.events("live").unwrap();
    let stream = events.subscribe().await.unwrap();
    let mut samples = Vec::with_capacity(LIVE);
    let start = Instant::now();
    for index in 0..LIVE {
        let step = Instant::now();
        events.emit_raw(&envelope(index)).await.unwrap();
        let record = stream.next().await.unwrap();
        assert_eq!(record.event, "tick");
        samples.push(step.elapsed().as_secs_f64() * 1_000.0);
    }
    let elapsed = start.elapsed().as_secs_f64();
    json!({
        "case": "emit_and_dispatch",
        "events": LIVE,
        "seconds": elapsed,
        "per_second": LIVE as f64 / elapsed,
        "p50_ms": percentile(samples.clone(), 0.50),
        "p95_ms": percentile(samples, 0.95),
    })
}

async fn fanout_case(db: &Database) -> Value {
    let events = db.events("fanout").unwrap();
    let streams: Vec<_> = {
        let mut streams = Vec::with_capacity(STREAMS);
        for _ in 0..STREAMS {
            streams.push(events.subscribe().await.unwrap());
        }
        streams
    };
    let start = Instant::now();
    for index in 0..LIVE {
        events.emit_raw(&envelope(index)).await.unwrap();
    }
    for stream in &streams {
        for _ in 0..LIVE {
            stream.next().await.unwrap();
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    json!({
        "case": "fanout_three_streams",
        "events": LIVE,
        "streams": STREAMS,
        "deliveries": LIVE * STREAMS,
        "seconds": elapsed,
        "per_second": (LIVE * STREAMS) as f64 / elapsed,
    })
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "events-bench.db".into());
    let _ = std::fs::remove_file(&path);
    let db = Database::open(path).await.unwrap();

    println!(
        "{}",
        json!({
            "case": "provenance",
            "package": env!("CARGO_PKG_NAME"),
            "version": env!("CARGO_PKG_VERSION"),
            "commit": commit(),
            "profile": "release",
            "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        })
    );
    for record in [
        emit_case(&db).await,
        live_case(&db).await,
        fanout_case(&db).await,
    ] {
        println!("{record}");
    }
}
