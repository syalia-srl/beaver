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

## Client comparison, 2026-11-29

Rust-core wheel `b2aa4ce` against released Beaver 2.5.0. CPython 3.12.3, system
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
