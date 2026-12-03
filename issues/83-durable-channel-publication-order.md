---
number: 83
title: "channel: order publication and registration across wall-clock rollback"
state: open
labels: []
---

## Contract

A live subscriber takes a committed SQLite snapshot and consumes later retained
inserts in sequence order. The sequence orders rows within each transaction.
Timestamps continue to identify rows in the released schema and sort history.
The event bus uses the same delivery path.

A SQLite trigger allocates a sequence for each compatible insert inside the
writer's transaction. A delete trigger removes the matching entry. A deleted
row is deliverable only if the hub already buffered it. A later insert at the
same timestamp has a new sequence. The released table and user version stay
unchanged. Existing rows need no backfill.

This adds a sequence lookup per registration, an indexed lookup per dispatched
row, and a side-index and SQLite sequence update per insert. A plain rowid
cursor could reuse the last identity after deletion. A wall-clock high-water
would change the timestamps seen by 2.5 and would still rely on external
writers agreeing to follow it.

Ordinary numeric-timestamp INSERT and DELETE through the released table are
supported, including 2.5. In-place updates and changes to triggers, schema, or
sequence state are outside the contract. Released 2.5 listeners still poll by
timestamp. Live delivery has no durable consumer acknowledgement.

## Measured cost

Three alternating native release runs on one GitHub-hosted runner compared
original main `e1ef170` with the sequence fix `7412e9d`. The accepted cost
prevents replay and missed publications when the clock jumps.

| Native median | Original main | Sequence fix | Change |
| --- | ---: | ---: | ---: |
| Channel publishes/s | 12,694 | 6,994 | −44.9% |
| Channel publish p95 | 53.5 µs | 72.5 µs | +35.6% |
| Channel publish and drain/s | 15,959 | 7,401 | −53.6% |
| Event emits/s | 12,960 | 7,172 | −44.7% |
| Event emit p95 | 60.8 µs | 76.6 µs | +26.1% |
| Event emit and dispatch/s | 8,373 | 7,590 | −9.3% |
| Event emit and dispatch p95 | 85.6 µs | 106.2 µs | +24.0% |

[Native benchmark job](https://github.com/syalia-srl/beaver/actions/runs/47022695660/job/143970153885).
A separate installed Python comparison measured 797 vs 3,271 event emits/s
(2.5.0 vs fixed 3.0) and includes other package differences. The benchmarks
cover no public JavaScript pubsub endpoint.

An independent SQLite 3.45.1 probe used four alternating runs per sync mode,
4,000 retained 80-byte payloads, one transaction per row, and auto-checkpoint
turned off. Original and fixed rows wrote 13,161 and 25,774 WAL bytes per row
in both modes and occupied 130 and 154 pages after checkpoint. NORMAL rates
were 20,566 and 14,307 rows/s, with clear taking 3.30 and 12.83 ms. FULL rates
were 763 and 692 rows/s. The order B-tree, timestamp index, and allocator
account for about one extra 4 KiB WAL frame each per single-row commit. A
prototype keeping a high-water tombstone used 21,653 WAL bytes per row and
15,664 NORMAL rows/s, with a slower 16.90 ms clear and 676 FULL rows/s. Clear
lets SQLite reuse pages. A separate 200,000-insert, 200-clear probe stayed at
23 pages with no retained mappings after each clear. Signed 64-bit sequence
exhaustion failed the next write atomically. These measurements apply to the
specified workloads.

## Coordination

PR #102 must take the same committed SQLite boundary and serialize with the
pump before its synchronous `subscribe()` returns. Run this command from the
repository root in the Installed wheel job after the normal Python suite and
before the wheel evidence upload. Use the combined wheel interpreter for
`PY30` and a separate interpreter with `beaver-db==2.5.0` for `PY25`.

```bash
"$PY30" spike/dict/tests/check_durable_pubsub_adapter.py "$PY25"
```

The wheel for `01316dd` raised `TransactionTimeoutError` in `:memory:`
when one task registered while another held an open write transaction.
Installed 2.5.0 registered synchronously and delivered the pending publication
once the scope committed. The repaired wheel from `080201f` passed both the
in-memory comparison and the independent 2.5.0 file-backed producer check in
[Installed wheel CI](https://github.com/syalia-srl/beaver/actions/runs/47094064837/job/144210270922).

For an independent recheck, run the same probe with `--memory-wheel` under the
old and repaired wheels, and with `--memory-reference` under installed 2.5.0.
The memory cases exercise pending commit, pending rollback after a clear,
committed clear and publish, retained history, multiple subscribers, and
independent database lifetimes. The file-backed case commits after synchronous
registration and delivers three ordered messages plus a marker on each
subscription. Locked and sealed pre-order archives preserve history and raise
the typed schema error on live registration. Repeat the check against a wheel
built from the resulting main revision when the combined histories land.

For #104, copy the complete SQLite snapshot, including the publication order
table, its unique index, both triggers, and its `sqlite_sequence` entry. On
reopen, Beaver validates the installed order table and triggers as a set. A
pre-sequence archive keeps history and can refuse live subscription until a
writable Beaver open installs ordering. The review exercised SQLite online
backup and `VACUUM INTO`. The combined #104 API round trip remains a required
check when the branches meet.
