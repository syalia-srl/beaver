# Local-file concurrency and speed, 2026-11-28

Baseline engine 6aad385 and candidate 01c350e. CPython 3.12.3, system SQLite
3.45.1, x86-64 Linux, four visible CPUs, ext4 on a separate mounted data
volume. Release builds throughout. These are short comparative trials on a
shared host with variable CPU and storage load, not capacity estimates.

For each version and backend, six workloads ran three times with 150
operations per process. Each process opened its own connection to the same
file before the timed barrier. Trials alternated backend order. Individual
writes and batches committed durably. Both backends used the same journal
mode within each comparison: DELETE before the change, WAL after it, with
FULL synchronous commits. The benchmark supplied the same 30-second lock
timeout to both. A separate regression tests default waiting and cancellation.
No benchmark worker retried a failed call. After every trial, a separate
SQLite connection checked the exact committed state and database integrity.

The baseline optimized wheel returned 132 errors out of 8,100 calls. The
candidate acknowledged all 8,100, verified 32,850 row mutations including
batches and atomic increments, and had zero integrity failures. Direct SQLite
completed all 8,100 calls in each series. Native subprocess tests additionally
exercise simultaneous file creation, eight clients updating one counter,
overlapping reads and writes, and killing a process with an active writer.

| Candidate workload | Beaver wheel | Python sqlite3 | Unit |
|---|---:|---:|---|
| One reader | 1,900 | 27,018 | reads/s |
| One writer | 103 | 114 | writes/s |
| Two writers | 104 | 109 | writes/s |
| Two writers and two readers | 103 | 110 | committed writes/s |
| Four counter writers and two readers | 85 | 120 | committed increments/s |
| Two batch writers and two readers | 3,130 | 4,331 | committed rows/s, 32 per batch |

The table uses the median throughput of three trials. With two writers and
two readers, median trial p95 was 57.35 ms for Beaver writes versus 13.49 ms
for sqlite3; read p95 was 0.785 ms versus 0.034 ms. With four writers updating
one counter, writer p95 rose to 165.72 ms versus 14.84 ms. Readers in these
mixed scenarios repeatedly read a seeded record and can finish before writers.
These numbers include contention and transaction costs but are not a sustained
constant-rate latency or fairness test.

In a separate single-process release Rust microbenchmark (three runs of 150
operations), the core achieved 107 durable writes/s versus 112 with direct
prepared rusqlite, and 9,305 reads/s versus 148,382. Median core read throughput
on the old version was 2,919/s. The directly comparable gap for the new version
is roughly 16x for a hot point read. Work still to profile includes
credential metadata checks, statement preparation, executor scheduling and
Python future creation. The measurements do not isolate their individual costs.

Raw files include trial counts, individual role latencies and errors. In
optimized-before.jsonl and optimized-after.jsonl, operations_s counts every
successful read, write transaction or batch once, and writes_s counts committed
rows across the trial interval. In native-before.jsonl and native-after.jsonl,
latencies are in microseconds. Reproduction commands and the release criteria
are in the parent directory's README.

## Client durability, 2026-11-29

Raw trials are in `clients-durability-2026-11-29.jsonl`, written by
`python benchmarks/clients.py /mnt/data/bench-data --operations 200 --rounds 3`
in the environment holding the release wheel and Beaver 2.5. Four backends ran
the same eight workloads: the Rust core at its new NORMAL default, the same core
with FULL opted in, and released 2.5 at both levels. Values are the median of
three rounds of 200 operations per backend and workload. All 96 trials reported
zero failed calls and a verified final state, and both wheels stay in WAL.

| workload | spike | spike-full | release-full | release-normal |
|---|---:|---:|---:|---:|
| dict write | 2046 | 100 | 44 | 311 |
| dict read | 3107 | 2592 | 2017 | 1658 |
| list write | 1734 | 101 | 39 | 284 |
| list read | 2239 | 2044 | 1156 | 1157 |
| queue write | 1970 | 100 | 44 | 293 |
| queue read | 1487 | 62 | 67 | 257 |
| log write | 1493 | 85 | 47 | 347 |
| log read | 863 | 1072 | 932 | 952 |

FULL costs what an fsync costs. Dictionary writes fall from 2,046 to 100
operations per second between the core's default and the opt-in, and p95 latency
rises from 0.58 ms to 16.82 ms; released 2.5 moves the same way between its two
levels, from 311 to 44. On this disk both wheels therefore commit at the fsync
rate when FULL is asked for and at WAL's NORMAL rate otherwise, which is the
level the released constructor has always used. Reads are unaffected by the
level in dict, list and log; the queue's empty read claims and commits, so it
follows the write path in every backend.


## Client comparison before the durability change, 2026-11-29

Taken at `b2aa4ce`, when the core still fixed `synchronous=FULL`. Rust-core wheel `b2aa4ce` against released Beaver 2.5.0. CPython 3.12.3, system
SQLite 3.45.1, x86-64 Linux, four visible CPUs, ext4 on a separate mounted data
volume. One process per trial, one connection, no contention, 200 operations
per trial, three rounds with the backend order alternating, no retries. Every
trial verified its stored state; no call failed.

| Workload | Rust core | 2.5 (FULL) | 2.5 (default NORMAL) | Unit |
|---|---:|---:|---:|---|
| Dict point write | 94 | 42 | 256 | writes/s |
| Dict point read | 1,867 | 1,281 | 1,078 | reads/s |
| List push | 91 | 41 | 224 | pushes/s |
| List index read | 1,586 | 894 | 1,019 | reads/s |
| Queue put | 98 | 42 | 246 | puts/s |
| Queue get | 92 | 67 | 216 | gets/s |
| Log append | 88 | 43 | 241 | appends/s |
| Log range, last 100 | 762 | 789 | 813 | reads/s |

Medians of three rounds. Latency percentiles are in the JSONL.

At equal durability the Rust core is 2.1 to 2.3 times faster on single writes
and 1.2 to 1.8 times on point reads, and log range reads are at parity. Against
the released default it is 2.4 to 2.7 times slower on writes, because it always
commits with `synchronous=FULL` while 2.5 defaults to `synchronous=NORMAL`;
reads stay equal or faster. The Rust core needs the same durability knob before
its write numbers are comparable to the shipped default.

## Blob point operations, 2026-11-29

Raw trials are in `clients-blob-2026-11-29.jsonl`, written by
`python benchmarks/clients.py /mnt/data/bench-data --operations 200 --rounds 3 --modality blob`.
Rust-core wheel at `b6ef3d4` plus this slice, against released Beaver 2.5.0.
Same host and method as the table above; each payload is 1 KiB of binary data
with a small metadata object, and every trial verified the stored bytes.

| Workload | Core (NORMAL) | Core (FULL) | 2.5 (FULL) | 2.5 (default) | Unit |
|---|---:|---:|---:|---:|---|
| Blob put, 1 KiB | 727 | 90 | 45 | 240 | puts/s |
| Blob get, 1 KiB | 1,039 | 1,169 | 1,179 | 1,277 | gets/s |

Medians of three rounds. At equal NORMAL durability the core is 3.0 times
faster on puts. At FULL it is 2.0 times faster on puts. Point reads are within
20% of the released client in every pairing, and the released default is the
fastest reader: a 1 KiB read is dominated by client overhead, not by the
engine, so this row does not repeat the dictionary's read advantage. Writes
carry the commit cost: p95 for a core FULL put was 17.6 ms against 40 ms for
2.5 FULL, and 5.8 ms for the released NORMAL default.

## Document point operations, 2026-11-29

Raw trials are in `clients-docs-2026-11-29.jsonl`, written by
`python benchmarks/clients.py /mnt/data/bench-data --operations 200 --rounds 3 --modality docs`.
Rust-core wheel at `4bc60d3` plus this slice, against released Beaver 2.5.0.
Same host and method as the tables above. Each document is a nested body of
about 100 bytes indexed with the released defaults (`fts=True`, `fuzzy=False`),
and every trial verified the stored document before reporting.

| Workload | Core (NORMAL) | Core (FULL) | 2.5 (FULL) | 2.5 (default) | Unit |
|---|---:|---:|---:|---:|---|
| Document index | 472 | 55 | 42 | 193 | docs/s |
| Document get | 978 | 1,004 | 1,342 | 1,317 | gets/s |

Medians of three rounds. At equal NORMAL durability the core is 2.4 times
faster on index calls, because it writes the row and its full-text rows in one
transaction instead of one per statement; at FULL it is 1.3 times faster. Point
reads are 25% slower than the released client: a get is one row plus a JSON
parse, so the PyO3 future and the client's decode dominate, the same shape the
blob slice measured. The index workload includes flattening the body and
writing one FTS row per string leaf; it does not include fuzzy trigrams.
