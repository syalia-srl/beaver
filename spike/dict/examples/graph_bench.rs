//! Graph baseline: one commit per link, one transaction, and the four reads.
//! One JSONL line per case, so a rerun is directly comparable.
//!
//!     cargo run --release --example graph_bench -- --n 2000 --queries 5000

use beaver_dict::Database;
use serde_json::json;
use std::time::Instant;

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
    let queries = value("--queries", 5_000);

    let file = tempfile::NamedTempFile::new().unwrap();
    let db = Database::open(file.path().display().to_string())
        .await
        .unwrap();

    let graph = db.graph("baseline").unwrap();
    let mut times = Vec::with_capacity(n);
    let started = Instant::now();
    for index in 0..n {
        let before = Instant::now();
        graph
            .link(
                format!("s{}", index % 1_000),
                format!("t{index}"),
                "L".into(),
                Some("{}".into()),
            )
            .await
            .unwrap();
        times.push(before.elapsed().as_secs_f64() * 1e6);
    }
    let seconds = started.elapsed().as_secs_f64();
    print("link", n, seconds, times);

    let transaction = db.transaction().await.unwrap();
    let scoped = transaction.graph("batched").unwrap();
    let mut times = Vec::with_capacity(n);
    let started = Instant::now();
    for index in 0..n {
        let before = Instant::now();
        scoped
            .link(
                format!("s{}", index % 1_000),
                format!("t{index}"),
                "L".into(),
                None,
            )
            .await
            .unwrap();
        times.push(before.elapsed().as_secs_f64() * 1e6);
    }
    transaction.finish(true).await.unwrap();
    let seconds = started.elapsed().as_secs_f64();
    print("link-tx", n, seconds, times);

    let mut times = Vec::with_capacity(queries);
    let started = Instant::now();
    for index in 0..queries {
        let before = Instant::now();
        graph
            .children(&format!("s{}", index % 1_000), None)
            .await
            .unwrap();
        times.push(before.elapsed().as_secs_f64() * 1e6);
    }
    print("children", queries, started.elapsed().as_secs_f64(), times);

    let mut times = Vec::with_capacity(queries);
    let started = Instant::now();
    for index in 0..queries {
        let before = Instant::now();
        graph
            .parents(&format!("t{}", index % n), None)
            .await
            .unwrap();
        times.push(before.elapsed().as_secs_f64() * 1e6);
    }
    print("parents", queries, started.elapsed().as_secs_f64(), times);

    let mut times = Vec::with_capacity(queries);
    let started = Instant::now();
    for index in 0..queries {
        let before = Instant::now();
        graph
            .edges(&format!("s{}", index % 1_000), Some("L"))
            .await
            .unwrap();
        times.push(before.elapsed().as_secs_f64() * 1e6);
    }
    print("edges", queries, started.elapsed().as_secs_f64(), times);

    let mut times = Vec::with_capacity(queries);
    let started = Instant::now();
    for index in 0..queries {
        let before = Instant::now();
        let target = index % n;
        graph
            .get(&format!("s{}", target % 1_000), &format!("t{target}"), "L")
            .await
            .unwrap();
        times.push(before.elapsed().as_secs_f64() * 1e6);
    }
    print("get", queries, started.elapsed().as_secs_f64(), times);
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
