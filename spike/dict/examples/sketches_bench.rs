//! Sketch benchmark: one million ids through the value, the two reads, the
//! count, a merge and the blob size. One JSONL line per case.
//!
//!     cargo run --release --example sketches_bench -- --all
//!     cargo run --release --example sketches_bench -- --n 200000

use beaver_dict::{Database, Sketch, SketchOptions};
use std::time::Instant;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let value = |name: &str, default: usize| {
        args.iter()
            .position(|a| a == name)
            .and_then(|at| args.get(at + 1))
            .and_then(|text| text.parse().ok())
            .unwrap_or(default)
    };
    let n = value("--n", 1_000_000);
    let probes = value("--probes", 100_000);

    let mut seen = Sketch::new(SketchOptions::default()).unwrap();
    let started = Instant::now();
    for item in 0..n {
        seen.add(format!("<{item}.support@mail.example>").as_bytes());
    }
    let add_seconds = started.elapsed().as_secs_f64();

    let started = Instant::now();
    let absent = (0..probes)
        .filter(|item| {
            seen.contains(format!("<absent-{item}@mail.example>").as_bytes())
                .unwrap()
        })
        .count();
    let absent_seconds = started.elapsed().as_secs_f64();

    let started = Instant::now();
    let _present = (0..probes)
        .filter(|item| {
            let at = (item * n) / probes;
            seen.contains(format!("<{at}.support@mail.example>").as_bytes())
                .unwrap()
        })
        .count();
    let present_seconds = started.elapsed().as_secs_f64();

    let started = Instant::now();
    let count = seen.count().unwrap();
    let count_seconds = started.elapsed().as_secs_f64();

    let started = Instant::now();
    let bytes = seen.to_bytes();
    let encode_seconds = started.elapsed().as_secs_f64();

    let mut daily = Sketch::new(SketchOptions::default()).unwrap();
    for item in 0..n / 2 {
        daily.add(format!("<{item}.support@mail.example>").as_bytes());
    }
    let mut month = seen.clone();
    let started = Instant::now();
    month.merge(&daily).unwrap();
    let merge_seconds = started.elapsed().as_secs_f64();

    let file = tempfile::NamedTempFile::new().unwrap();
    let db = Database::open(file.path().display().to_string())
        .await
        .unwrap();
    let store = db.sketch("bench", SketchOptions::default()).unwrap();
    let started = Instant::now();
    for item in 0..n {
        store
            .add(format!("<{item}.support@mail.example>").as_bytes())
            .await
            .unwrap();
    }
    let store_seconds = started.elapsed().as_secs_f64();
    store.flush().await.unwrap();
    let flushes = n / 10_000;
    let stored = store.count().await.unwrap();

    println!(
        r#"{{"case":"store","n":{},"add_us":{:.3},"add_per_s":{:.0},"flushes":{},"count":{},"bytes":{}}}"#,
        n,
        store_seconds * 1e6 / n as f64,
        n as f64 / store_seconds,
        flushes,
        stored,
        std::fs::metadata(file.path()).unwrap().len(),
    );

    println!(
        r#"{{"case":"million-ids","n":{},"add_us":{:.3},"add_per_s":{:.0},"absent_probes":{},"absent_fp":{:.5},"contains_absent_us":{:.3},"contains_present_us":{:.3},"count":{},"count_us":{:.1},"merge_two_half":true,"merge_us":{:.1},"bytes":{},"encode_us":{:.1},"saturated":{}}}"#,
        n,
        add_seconds * 1e6 / n as f64,
        n as f64 / add_seconds,
        probes,
        absent as f64 / probes as f64,
        absent_seconds * 1e6 / probes as f64,
        present_seconds * 1e6 / probes as f64,
        count,
        count_seconds * 1e6,
        merge_seconds * 1e6,
        bytes.len(),
        encode_seconds * 1e6,
        seen.saturated(),
    );
}
