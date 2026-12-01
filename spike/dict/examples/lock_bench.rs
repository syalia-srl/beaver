//! Lock baseline: uncontended acquire/release, a transaction-scoped pair, and
//! one waiter behind a holder. One JSONL line per case, so a rerun is directly
//! comparable.
//!
//!     cargo run --release --example lock_bench -- --n 2000 --waits 200

use beaver_dict::{Database, LockOptions};
use serde_json::json;
use std::time::{Duration, Instant};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let value = |name: &str, default: usize| {
        args.iter()
            .position(|argument| argument == name)
            .and_then(|at| args.get(at + 1))
            .and_then(|text| text.parse().ok())
            .unwrap_or(default)
    };
    let n = value("--n", 2_000);
    let waits = value("--waits", 200);

    let directory = std::env::var_os("BEAVER_BENCH_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let file = directory.join(format!("beaver-lock-bench-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let db = Database::open(file.display().to_string()).await.unwrap();

    let lock = db.lock("bench").unwrap();
    let mut times = Vec::with_capacity(n);
    let started = Instant::now();
    for _ in 0..n {
        let before = Instant::now();
        lock.acquire(false).await.unwrap();
        lock.release().await.unwrap();
        times.push(before.elapsed().as_secs_f64() * 1e6);
    }
    print("acquire-release", n, started.elapsed().as_secs_f64(), times);

    let transaction = db.transaction().await.unwrap();
    let scoped = transaction.lock("bench-tx").unwrap();
    let mut times = Vec::with_capacity(n);
    let started = Instant::now();
    for _ in 0..n {
        let before = Instant::now();
        scoped.acquire(false).await.unwrap();
        scoped.release().await.unwrap();
        times.push(before.elapsed().as_secs_f64() * 1e6);
    }
    transaction.finish(true).await.unwrap();
    print(
        "acquire-release-tx",
        n,
        started.elapsed().as_secs_f64(),
        times,
    );

    let holder = db
        .lock_with(
            "wait",
            LockOptions {
                lock_ttl: Duration::from_secs(60),
                ..LockOptions::default()
            },
        )
        .unwrap();
    let mut times = Vec::with_capacity(waits);
    let started = Instant::now();
    for _ in 0..waits {
        holder.acquire(false).await.unwrap();
        let waiter = db
            .lock_with(
                "wait",
                LockOptions {
                    timeout: Some(Duration::from_secs(5)),
                    poll_interval: Duration::from_millis(1),
                    ..LockOptions::default()
                },
            )
            .unwrap();
        let releaser = holder.clone();
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            releaser.release().await.unwrap();
        });
        let before = Instant::now();
        waiter.acquire(true).await.unwrap();
        times.push(before.elapsed().as_secs_f64() * 1e6);
        waiter.release().await.unwrap();
        release.await.unwrap();
    }
    print(
        "wait-for-holder",
        waits,
        started.elapsed().as_secs_f64(),
        times,
    );

    drop(db);
    let _ = std::fs::remove_file(&file);
}

fn print(case: &str, operations: usize, seconds: f64, mut times: Vec<f64>) {
    times.sort_by(f64::total_cmp);
    let p50 = times[(operations - 1) / 2];
    let p95 = times[(95 * operations).div_ceil(100) - 1];
    println!(
        "{}",
        json!({
            "engine": "native",
            "profile": "release",
            "case": case,
            "operations": operations,
            "ops_s": (operations as f64 / seconds).round(),
            "p50_us": p50,
            "p95_us": p95,
        })
    );
}
