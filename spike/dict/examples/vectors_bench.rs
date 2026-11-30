//! Vector search benchmark: the exact tier on a 2D map, and the graph on
//! 128D and 1000D embeddings. Writes one JSONL line per case.
//!
//!     cargo run --release --example vectors_bench -- --all
//!     cargo run --release --example vectors_bench -- --n 100000 --dim 128

use beaver_dict::{Database, Metric, Near, VectorOptions};
use std::io::Write;
use std::time::Instant;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }

    fn vector(&mut self, dim: usize) -> Vec<f32> {
        (0..dim).map(|_| (self.next() * 2.0 - 1.0) as f32).collect()
    }

    /// Real embeddings cluster: a point near one of a few hundred centres.
    /// Uniform noise in 128D has no neighbour structure at all, and every
    /// approximate index — this one included — degenerates on it.
    fn clustered(&mut self, centres: &[Vec<f32>], sigma: f32) -> Vec<f32> {
        let centre = &centres[(self.next() * centres.len() as f64) as usize % centres.len()];
        centre
            .iter()
            .map(|value| value + ((self.next() * 2.0 - 1.0) as f32) * sigma)
            .collect()
    }
}

fn percentile(sorted: &[f64], at: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() as f64) * at).ceil() as usize;
    sorted[index.saturating_sub(1).min(sorted.len() - 1)]
}

struct Case {
    name: &'static str,
    n: usize,
    dim: usize,
    metric: Metric,
    exact_bytes: usize,
    m: usize,
    ef_construction: usize,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let flag = |name: &str| {
        args.iter()
            .position(|arg| arg == name)
            .and_then(|index| args.get(index + 1))
            .and_then(|value| value.parse::<usize>().ok())
    };
    let all = args.iter().any(|arg| arg == "--all") || args.len() == 1;
    let mut cases = vec![
        Case {
            name: "map-2d",
            n: 500_000,
            dim: 2,
            metric: Metric::Euclid,
            exact_bytes: 48 * 1024 * 1024,
            m: 16,
            ef_construction: 200,
        },
        Case {
            name: "embed-128d",
            n: 100_000,
            dim: 128,
            metric: Metric::Cosine,
            exact_bytes: 48 * 1024 * 1024,
            m: 16,
            ef_construction: 200,
        },
        Case {
            name: "embed-1000d",
            n: 20_000,
            dim: 1000,
            metric: Metric::Cosine,
            exact_bytes: args
                .iter()
                .position(|arg| arg == "--budget")
                .and_then(|index| args.get(index + 1))
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(48 * 1024 * 1024),
            m: 16,
            ef_construction: 50,
        },
    ];
    let chosen = flag("--n").map(|n| {
        let dim = flag("--dim").unwrap_or(1000);
        let case = Case {
            name: "custom",
            n,
            dim,
            metric: if args.iter().any(|arg| arg == "--euclid") {
                Metric::Euclid
            } else {
                Metric::Cosine
            },
            exact_bytes: args
                .iter()
                .position(|arg| arg == "--budget")
                .and_then(|index| args.get(index + 1))
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(48 * 1024 * 1024),
            m: 16,
            ef_construction: 100,
        };
        vec![case]
    });
    let mut cases = match chosen {
        Some(cases) => cases,
        None if all => cases,
        None => {
            cases.retain(|case| args.iter().any(|arg| arg == case.name));
            cases
        }
    };
    if cases.is_empty() {
        return Err("no case selected".into());
    }
    let _ = &mut cases;
    let queries = flag("--queries").unwrap_or(200);
    let k = flag("--k").unwrap_or(10);
    let root = std::env::var("BEAVER_BENCH_DIR").unwrap_or_else(|_| {
        if std::path::Path::new("/mnt/data").is_dir() {
            "/mnt/data".into()
        } else {
            std::env::temp_dir().to_string_lossy().into_owned()
        }
    });
    let directory = std::path::Path::new(&root).join(format!("beaver-vectors-{}", std::process::id()));
    std::fs::create_dir_all(&directory)?;
    let output = std::path::Path::new("benchmarks/results").join(format!(
        "vectors-{}.jsonl",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
    ));
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&output)?;
    println!("writing {}", output.display());

    for case in cases {
        let path = directory.join(format!("{}.db", case.name));
        let _ = std::fs::remove_file(&path);
        let db = Database::open(path.to_string_lossy().into_owned()).await?;
        let collection = db.vectors_with(
            case.name,
            VectorOptions {
                dim: Some(case.dim),
                metric: case.metric,
                exact_bytes: case.exact_bytes,
                m: case.m,
                ef_construction: case.ef_construction,
                ..Default::default()
            },
        )?;
        let mut rng = Rng(0x5eed + case.n as u64);
        let centres: Vec<Vec<f32>> = (0..200).map(|_| rng.vector(case.dim)).collect();
        let started = Instant::now();
        {
            let session = db.session(Some(true)).await?;
            let collection = session.vectors_with(
                case.name,
                VectorOptions {
                    dim: Some(case.dim),
                    metric: case.metric,
                    exact_bytes: case.exact_bytes,
                    m: case.m,
                    ef_construction: case.ef_construction,
                    ..Default::default()
                },
            )?;
            let mut rows = Vec::with_capacity(case.n);
            for index in 0..case.n {
                let vector = if case.dim > 8 {
                    rng.clustered(&centres, 0.15)
                } else {
                    rng.vector(case.dim)
                };
                rows.push((format!("v{index:08}"), vector));
                if rows.len() == 10_000 {
                    collection.set_many(std::mem::take(&mut rows)).await?;
                }
            }
            if !rows.is_empty() {
                collection.set_many(rows).await?;
            }
            session.finish(true).await?;
        }
        let insert_ms = started.elapsed().as_secs_f64() * 1000.0;

        let bytes = case.n * case.dim * 4;
        let graph = bytes > case.exact_bytes;
        let built = Instant::now();
        if graph {
            collection.create_index().await?;
        }
        let build_ms = if graph {
            built.elapsed().as_secs_f64() * 1000.0
        } else {
            0.0
        };

        // One query before the measurement: the first search of a collection
        // loads its arena from the file, and that cost belongs in first_ms,
        // not in the distribution of a warmed index.
        let first = Instant::now();
        let _ = collection
            .near(rng.clustered(&centres, 0.15), Near::k(k))
            .await?;
        let first_ms = first.elapsed().as_secs_f64() * 1000.0;

        let mut engine: Vec<f64> = Vec::with_capacity(queries);
        let mut queries_vec: Vec<Vec<f32>> = Vec::with_capacity(queries);
        let mut totals: Vec<f64> = Vec::with_capacity(queries);
        let mut recall_hits = 0.0;
        let mut recall_total = 0.0;
        let truth: Vec<Vec<String>> = if graph {
            let mut truth = Vec::with_capacity(queries);
            for _ in 0..queries {
                let query = if case.dim > 8 {
                    rng.clustered(&centres, 0.15)
                } else {
                    rng.vector(case.dim)
                };
                let exact = collection.near(query.clone(), Near::exact(k)).await?;
                truth.push(exact.hits.into_iter().map(|hit| hit.id).collect());
                queries_vec.push(query);
            }
            truth
        } else {
            for _ in 0..queries {
                queries_vec.push(rng.vector(case.dim));
            }
            Vec::new()
        };
        for (index, query) in queries_vec.iter().enumerate() {
            let at = Instant::now();
            let found = collection.near(query.clone(), Near::k(k)).await?;
            totals.push(at.elapsed().as_secs_f64() * 1000.0);
            engine.push(f64::from(found.stats.millis));
            if graph {
                let ids: Vec<&String> = found.hits.iter().map(|hit| &hit.id).collect();
                recall_hits += ids
                    .iter()
                    .filter(|id| truth[index].iter().any(|wanted| &wanted == *id))
                    .count() as f64;
                recall_total += truth[index].len() as f64;
            }
        }
        totals.sort_by(|a, b| a.total_cmp(b));
        engine.sort_by(|a, b| a.total_cmp(b));
        let stats = collection.stats().await?;
        let line = format!(
            "{{\"case\":\"{}\",\"n\":{},\"dim\":{},\"metric\":\"{}\",\"tier\":\"{}\",\"insert_ms\":{:.0},\"build_ms\":{:.0},\"first_ms\":{:.3},\"engine_p50_ms\":{:.3},\"p50_ms\":{:.3},\"p95_ms\":{:.3},\"p99_ms\":{:.3},\"recall\":{},\"k\":{},\"queries\":{},\"index_bytes\":{},\"values_bytes\":{},\"date\":\"2026-11-30\"}}",
            case.name,
            case.n,
            case.dim,
            case.metric.as_str(),
            stats.tier,
            insert_ms,
            build_ms,
            first_ms,
            percentile(&engine, 0.50),
            percentile(&totals, 0.50),
            percentile(&totals, 0.95),
            percentile(&totals, 0.99),
            if graph {
                format!("{:.4}", recall_hits / recall_total.max(1.0))
            } else {
                "1.0".to_owned()
            },
            k,
            queries,
            stats.arena_bytes,
            bytes,
        );
        println!("{line}");
        writeln!(file, "{line}")?;
        if graph {
            // The ladder the recall target is chosen from: what the graph
            // actually retrieves at each width on this data.
            let curve = collection.calibrate(k, 32).await?;
            for point in &curve.points {
                let row = format!(
                    "{{\"case\":\"{}\",\"kind\":\"curve\",\"ef\":{},\"recall\":{:.4},\"sd\":{:.4},\"p95_us\":{},\"samples\":{},\"date\":\"2026-11-30\"}}",
                    case.name, point.ef, point.recall, point.sd, point.p95_us, point.samples
                );
                println!("{row}");
                writeln!(file, "{row}")?;
            }
            file.flush()?;
        }
        let _ = std::fs::remove_file(&path);
    }
    Ok(())
}
