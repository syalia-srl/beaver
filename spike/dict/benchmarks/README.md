# Native dictionary concurrency and performance gates

Applications may open one local file from multiple independent native
processes. Each process owns its connection. All clients must use normal
SQLite locking on a local filesystem that supports SQLite's locking and shared
memory requirements. The persistent browser pool has a different ownership
model; this native-process gate does not certify simultaneous browser tabs.

## Correctness

- A completed write is committed. An independent reader opening a subsequent
  transaction observes it. A transaction reading an earlier snapshot may
  continue to see the previous committed value.
- Ordinary simultaneous opens, reads and writes must complete under finite
  contention. SQLite serializes write transactions. A waiting writer must
  never overwrite a concurrent committed increment or leak a partial batch.
- A read-modify-write operation must use one write transaction. Independent
  get and set calls cannot together guarantee an atomic increment.
- An explicit deadline or cancellation can terminate a pending operation.
  Never retry a caller's transaction callback or external side effects behind
  its back. A caller upgrading an obsolete read snapshot may need to restart
  its transaction. Report that condition explicitly.
- Disk full, corruption, I/O errors, process death and unsupported filesystem
  semantics must remain visible. Terminating a process during an uncommitted
  write must leave its changes rolled back and the file usable.
- Check final row identities, values, counter totals and SQLite integrity
  after reopening. Count every failed call. Report failure even when aggregate
  throughput looks good. Ordinary lock contention is a release blocker if a
  mixed workload with short transactions produces any failed operation.

## Performance

Compare the installed **release** wheel against the host Python sqlite3 module,
and the Rust release build against direct prepared rusqlite statements. Use the
same filesystem, SQLite library, journal mode, durability, values, row counts
and transaction boundaries. Keep readers and writers in distinct OS processes.
Run trials sequentially, alternate backend order, start the timer after the
process barrier, and report operations/second, confirmed rows/second and p95
latency separately by role. A batch of 32 rows is one transaction.
Separate read, single-write, batch and contention results. Record host load
and all errors. Maximum and p99 latency are available in the JSONL output.

Comparative speed is a migration criterion for every modality. Report the
ratio to direct SQLite and investigate the largest absolute overhead. Fix
durability settings before tuning. A faster result obtained by weakening
commit guarantees does not count. These workloads cover small unencrypted
JSON records; measure larger or encrypted payloads separately.

## Run

From the dictionary crate, install the wheel built with
`maturin build --release --locked` in an isolated environment. Use an existing
directory on the intended data volume for temporary databases. Both commands
below use release code. A nonzero Python benchmark exit means at least one
failed operation or a failed data check. The benchmark never retries calls
at the application layer.

```bash
python benchmarks/processes.py /path/to/data-volume --operations 150 --repeats 3 > trials.jsonl
cargo run --release --locked --example dict_latency -- /path/to/data-volume 300 > native.jsonl
```

The native microbenchmark opens both clients in one process and measures them
separately. It isolates bridge and engine overhead from process contention.
The multi-process harness uses fresh files, seeded through Beaver, and leaves
journal mode at the engine default for both clients. The raw
baseline deliberately performs the minimal SQLite work for the same logical
operation. It performs JSON conversion, but omits Beaver's TTL and credential
validation.

See [measured results and raw trials](results/README.md).

## Client comparison

`clients.py` measures the Rust-core wheel against released Beaver 2.5 on the
same four modalities, one workload per modality: a point write and a point
read for dicts, lists, queues and logs. Every trial owns its process and its
database file; the driver alternates backend order between rounds, starts the
timer after the database is open and prefills read collections outside the
measurement. No call is retried, and each trial verifies the stored state
before reporting.

```bash
python benchmarks/clients.py /path/to/data-volume --operations 200 --rounds 3 \
    --out benchmarks/results/clients.jsonl
```

The three backend names name a durability policy as well as a library:

- `spike` is the Rust-core wheel, which commits with `synchronous=FULL`.
- `release-full` is Beaver 2.5 with `pragma_synchronous=True`, the same
  durability.
- `release-normal` is Beaver 2.5 with its default `synchronous=NORMAL`.

Compare `spike` with `release-full` for library overhead and with
`release-normal` for the behaviour a user gets without opting into FULL.

## Vector search

`examples/vectors_bench.rs` measures the two tiers of `vectors()`: the exact
scan on a map and the graph on embeddings. Each case reports insert time, build
time, the first query (which loads the arena), the time inside the engine, and
p50/p95/p99 for the whole call, plus recall@10 against an exact scan and the
measured `ef` ladder the recall target is chosen from.

    BEAVER_BENCH_DIR=/mnt/data cargo run --release --example vectors_bench -- --all --queries 100
    cargo run --release --example vectors_bench -- --n 100000 --dim 128 --budget 1048576

The databases go to `$BEAVER_BENCH_DIR` (or the temp directory) and are deleted
after each case; results are appended to `benchmarks/results/vectors-*.jsonl`.
Embedding cases use 200 cluster centres, because uniform random vectors in 128
dimensions have no neighbour structure and every approximate index degenerates
on them.

## Lock baseline

`examples/lock_bench.rs` measures the engine alone: one uncontended
acquire/release pair, the same pair inside one transaction, and a waiter behind
a holder that releases after 1 ms. Every case line is labelled `engine=native`
and `profile=release`; the file is `results/lock-2026-12-01.jsonl`.

    BEAVER_BENCH_DIR=/path/on/data/volume cargo run --release --locked --example lock_bench -- --n 2000 --waits 200

The 2026-12-01 run was rebuilt from the owner-policy source commit
`c8f8b13`; the measured binary is
`286194b7d325f99d79bf1d9131ed29ddeda88bbf30b2d7270207402eed228bb4`.
The first JSONL line records that commit, the combined digest
`d0ce550b076e6e209de1c6903b776b2ac0c385c4f0b63a96f26c390351c0ddd8`
over the four source files, the individual module digests, the release
profile, rustc/cargo 1.96.0, SQLite 3.45.1, the host, the build command and
the binary hash. The combined digest is the SHA-256 of the sorted
`name sha256(file)` lines for `lock.rs`, `lock_schema.rs`, `Cargo.toml` and
`Cargo.lock`. Three rounds ran in this evidence file; the medians are:

| Case | p50 | p95 |
|---|---:|---:|
| acquire + release | 373 µs | 758 µs |
| acquire + release in one transaction | 221 µs | 434 µs |
| waiter behind a 1 ms holder | 2,723 µs | 3,623 µs |

The pair costs one commit per acquire and one per release; the waiter figure
is the 1 ms release delay plus the 1–2 ms poll interval, not engine work. The
per-operation scope capture and in-flight guard add one short mutex section to
each call.

`benchmarks/lock_python.py` compares the whole installed call path of released
Beaver 2.5 against the 3.0 release wheel. Each trial owns its process and file,
the driver alternates the backend order between three rounds, every case warms
first, and the summary uses the median p50. The raw run is
`results/lock-python-2026-12-01.jsonl`; its first line records the interpreters,
SQLite, host, CPU count, the four shared-core files (`source_sha` `c8f8b13`,
unchanged since), the commit the wheel was built from (`wheel_source_sha`
`2ad9f43`) and the 3.0 wheel SHA-256. The wheel SHA-256 is
`539b5bed9113a357e0a01c61851a05291ca5c11a5aa2e8248483cbae5caa1b1c`.

The wait case now releases the holder from the task that acquired it, because
a nonowner release no longer matches a row. Both backends run the same
harness.

    python benchmarks/lock_python.py --python25 /path/to/beaver-2.5/bin/python         --python30 /path/to/beaver-3.0/bin/python         --out benchmarks/results/lock-python-2026-12-01.jsonl

| Case | 2.5 p50 | 3.0 p50 | Ratio |
|---|---:|---:|---:|
| acquire + release, 1,000 per round | 2,618 µs | 1,260 µs | 0.48× |
| renew, 1,000 per round | 622 µs | 575 µs | 0.92× |
| waiter behind a 1 ms holder, 100 per round | 6,222 µs | 4,495 µs | 0.72× |

The ratio is 3.0 ÷ 2.5, so below 1 is faster. The wheel spends most of the
acquire/release time in the two commits, not in the wait loop; the 3.0 engine
alone is 373 µs for the same pair. The wait figure is dominated by the 1 ms
release delay and the 1–2 ms poll interval both clients share, so it is a
contention baseline, not a scheduler benchmark. This is one three-round sample
on a shared four-vCPU host: the 3.0 renew medians were 512, 617 and 575 µs, so
the 0.92× ratio sits inside the round-to-round spread.

The benchmark results are committed after the source commit they measured. The
evidence commit is a child that only records those results; it did not build the
binary or the wheel.

## Graph baseline

`examples/graph_bench.rs` links two thousand edges one commit at a time, then
the same count through one transaction, and measures children, parents, edges
and get over the populated collection. It reports p50/p95 and operations per
second per case as JSONL, so a rerun with the same arguments is directly
comparable. It is a small engine baseline, not a capacity estimate. Every line
carries `"engine":"native"` and `"profile":"release"`; those figures never
describe the wheel.

    TMPDIR=/path/on/data/volume cargo run --release --locked --example graph_bench -- --n 2000 --queries 5000

The 2026-11-30 run is in `results/graph-2026-11-30.jsonl`: 161 µs per
single-commit link, 94 µs per link inside one transaction, and 95–114 µs p50
for the four read paths.

`benchmarks/graph_python.py` measures the whole installed call path of released
Beaver 2.5 against the 3.0 wheel, with the same 2,000 edges, insertion order,
metadata and 5,000 reads per case. It alternates the backend order between
rounds, warms every case, and reports p50/p95 over repeated runs:

    python benchmarks/graph_python.py --python25 /path/to/beaver-2.5/bin/python \
        --python30 /path/to/beaver-3.0/bin/python \
        --out benchmarks/results/graph-python-2026-11-30.jsonl

The first review measured a **debug** wheel: `children`, `edges` and `get` were
1.6–2.4× slower than 2.5 while `link` was already faster. That wheel was a dev
profile; the release wheel built with `maturin build --release --locked` is the
artifact under test. In the committed 2026-11-30 run, `children` is 1.09×,
`edges` 1.02×, `parents` 0.56×, `link` 0.19× and `get` 1.47× the 2.5 time
(ratio is 3.0 ÷ 2.5, so below 1 is faster). `get` remains the one read above
2.5 because every call pays the shared pyo3/tokio bridge and the metadata row
is not in the covering primary-key entry; the engine-only `get` p50 is 95 µs.
Closing that residual needs a shared read-path change (skip the per-call
savepoint or amortize the bridge), which is outside this graph slice.

## Channels

One workload on one SQLite file, every publish committed: 2,000 appends,
`history(100)` and `count` medians over 20 warm calls, then a 500-message live
stream with a registered listener. Same host, SQLite 3.45.1 and Python 3.12.3.
The 2.5 artifact is the PyPI wheel
`beaver_db-2.5.0-py3-none-any.whl` (sha256
`cd4408be1866bb33f3bbbe3450a16c07128fda4f5b606fba069219adfa0478d3`); the 3.0
artifact is the release wheel named in the JSONL. Run each with the Python
that owns the distribution:

```bash
python benchmarks/channel_python.py beaver /path/to/25.db 2000 500
python benchmarks/channel_python.py beaver_spike /path/to/30.db 2000 500 /path/to/wheel.whl
cargo run --release --locked --example channel_bench -- channel-bench.db
```

| Case | 2.5 wheel | 3.0 wheel | Native 3.0 |
|---|---|---|---|
| publish, 2,000 sequential | 266/s, p50 2.94 ms | 963/s, p50 0.53 ms | 3,207/s, p50 0.13 ms |
| publish, 8 channels | — | — | 3,172/s |
| history(100), 2,000 rows | 1.61 ms | 1.50 ms | 0.37 ms |
| count, 2,000 rows | 0.65 ms | 0.62 ms | 1.02 ms |
| publish + listen, 500 messages | 242/s | 1,173/s | 3,639/s (1,000) |

Raw lines: [channel-python-2026-12-01.jsonl](results/channel-python-2026-12-01.jsonl)
and [channel-2026-12-01.jsonl](results/channel-2026-12-01.jsonl). The write gap
is the manager lock plus the Python bridge on the 2.5 side; reads are at
parity. The native count includes one savepoint read, so it can be slower than
the wheel's cached path on a small table.
