---
number: 81
title: "Port channel storage to the 3.0 Rust core: five operations, factory and local delivery"
state: open
labels:
- enhancement
---

# Port channel storage to the 3.0 Rust core: five operations, factory, local delivery

## 1. Summary

Port the channel modality to the 3.0 shared Rust core (`spike/dict`): the
released `__beaver_pubsub_log__` storage, the five public 2.5 operations
(`publish`, `listen`, `history`, `clear`, `count`), the `channel()` factory and
the transaction-scoped form, plus the Python wheel adapter needed to prove
parity. Delivery is local-only by decision C2; the browser, CLI, server and
remote adapters stay for the client phase. No schema change, no 2.5 release.

Bounded scope: the Rust engine, the Python wheel binding, synthetic
differential tests at both public boundaries, an installed-2.5 exchange, a
multi-process test and a benchmark. No new channel features, no events port.

## 2. Why now

The contract inventory lists channel as the last storage-only manager in the
C2 group with no 3.0 counterpart: five operations, a released table and a
process-local listener. Locks and graphs are already ported. Channels add the
one thing the other modalities do not have, a live stream, so the delivery
contract has to be measured rather than assumed.

## 3. Reference behaviour, measured on installed 2.5.0

Probes run against `beaver-db==2.5.0` on a fresh file:

- Rows are `(timestamp REAL PRIMARY KEY, channel_name TEXT NOT NULL,
  message_payload TEXT NOT NULL)` with `idx_pubsub_channel_timestamp` on
  `(channel_name, timestamp)`. `timestamp` is nullable: the 2.5 DDL never
  added `NOT NULL`. Two indexes exist, the implicit primary key and the named
  channel index.
- `publish` stamps `time.time()`, inserts and returns `None`. Every publish is
  a committed transaction. 2,000 publishes took 7.5 s (266/s, p50 2.94 ms) on
  the benchmark host; the cost is the manager lock plus one commit.
- `history(limit=100)` runs `ORDER BY timestamp DESC LIMIT ?` and reverses the
  rows, so callers get the newest N in chronological order. `limit=0` is
  empty and a negative limit is SQLite's "no limit".
- `count` and `clear` are per channel; another channel keeps its rows.
- One `PubSubEngine` per open database polls the table every 100 ms,
  dispatches each row to the queues registered at that moment and advances a
  high-water timestamp. A subscription is one unbounded `asyncio.Queue`.
- An empty subscription stores history and delivers nothing. A subscription
  created after the poller passed a row does not replay it (measured: published
  before `listen`, missed). Two subscribers each receive every message
  published while both are registered, in timestamp order.
- The queue is unbounded: 2,000 publishes with a non-consuming subscription
  left all 2,000, no publisher block and no backpressure.
- `break`, generator close and task cancellation run the `finally` and
  unregister the queue. Cancelling a task blocked in `queue.get()` does not
  lose already-published rows for that subscription's lifetime.
- A second database handle or a second process on one file has its own hub but
  reads the same table, so a live listener receives the other side's committed
  rows (measured both directions).
- Inside `async with db.transaction()` a publish joins the transaction: a
  listener on the same connection saw the uncommitted row before commit and a
  rollback left it undelivered in the table but already handed to the queue.
  A rollback removed the row.
- A typed channel serializes a `BaseModel` with `model_dump_json`, other
  values with `json.dumps`; the model validates on read, not on publish.

## 4. What ships

- `spike/dict/src/channel_schema.rs`: create and validate the released table,
  its primary key and `idx_pubsub_channel_timestamp`; refuse a foreign shape
  before repairing an index.
- `spike/dict/src/channel.rs`: `Channel` over the shared `Owner` path
  (database or transaction), `ChannelMessage` carrying the raw JSON payload,
  `Subscription`, plus `Database::channel`/`Session::channel`. A hub per open
  database registers subscriptions, records each registration instant, and a
  demand-driven pump reads rows after the high-water mark and fans them to
  every subscription that predates each row. No background task; a waiter
  sleeps one poll interval at a time and a same-process publish wakes it.
- `spike/dict/src/python/channels.rs`, `Db::channel`, `Tx::channel` and the
  `beaver_spike` wrapper (`AsyncBeaverChannel`, `ChannelMessage`,
  `db.channel()`).
- Rust unit, integration, multi-process and installed-2.5 exchange tests; a
  wheel suite and a differential test that runs the same scenario against
  `beaver` 2.5.0 and `beaver_spike` and compares the results.
- The channel modules in the shared-core coverage gate, with re-rolled line
  and branch counters.
- A repeatable native benchmark and a released-wheel comparison with artifact
  provenance.
- Contract-matrix rows updated with the executed wheel evidence and the Rust
  mapping.

## 5. Decisions and deviations

- **No replay.** A subscription receives messages published after it was
  created. 2.5's delivery of a pre-registration row depended on whether the
  poller had already read it; 3.0 makes the boundary deterministic. The
  differential test asserts the same observable outcome on both.
- **Committed-only.** 2.5's poller shared the writer's connection and could
  hand a listener a row that a later rollback discarded. 3.0 reads through the
  normal connection lock, so a listener sees rows after commit. Listening
  inside an open transaction is refused loudly instead of deadlocking on the
  held connection.
- **Timestamp collisions are nudged.** The released primary key is a
  wall-clock float, so two concurrent publishers can land on the same value.
  2.5 raises an integrity error; 3.0 nudges the later row by one ULP, as the
  lock slice does for its own primary key. Ordering is preserved.
- **Unbounded queue.** The 2.5 contract has no backpressure and a slow
  consumer grows memory; 3.0 keeps that. The known gap is recorded, not
  silently capped.
- **Local-only.** No browser, CLI, server or remote binding, no `events`
  port. `listen` never crosses a wire.

## 6. Acceptance

- `cargo test --locked --lib` and `--tests` green; the channel reference test
  runs against installed 2.5.0.
- The wheel suite covers the five operations, the factory, typed models,
  multi-subscriber fan-out, empty/late subscription, ordering, cancellation,
  transactions, two handles, database-close wake/cleanup/no-delivery and the
  third-writer cursor regression.
- The differential test compares the installed 2.5 and 3.0 boundaries and
  finds no difference on the deterministic scenarios.
- The exchange test alternates 2.5 and Rust over one file, proves live
  delivery in both directions, byte-compares the unrelated dict/list/log rows
  and ends with `PRAGMA integrity_check = ok`; the schemas are identical.
- The two-process test publishes and listens in both directions.
- `coverage/log_core.sh` still pins an exact 100% line and branch union with
  the channel modules included.
- `make contract-check` passes with the channel rows showing the wheel and
  Rust evidence.

## 7. Review fixes (2026-12-01)

- **Timestamp under the writer lock.** `publish_raw` now reads the wall clock
  inside the write operation, after `BEGIN IMMEDIATE` (or the session's writer
  reservation). A third connection can no longer commit a later row while a
  publisher is waiting and then lose that publisher's earlier row to the
  listener cursor. The transaction stays open in the regression so the
  external row is visible and advances the cursor before the transaction row
  commits; the previous wheel delivered one row and timed out on the second,
  the fixed wheel delivered both once in commit order.
- **Idle hub.** The first subscriber on a hub with no live subscriptions starts
  its mark at its own registration instant. It no longer reads a 50,000-row
  idle backlog and drops every row in the dispatch filter. Median first
  delivery after 50,000 idle rows fell from 0.149 s to 0.0023 s.
- **Wake, close and contention.** A generation recorded before the read closes
  the same-process lost-wake window. `AsyncBeaverDB.close()` closes live
  subscriptions, wakes a blocked waiter, leaves no registration and delivers
  no buffered message. `next` retries `LockTimeout` from another task holding
  the handle past `connection_timeout`; SQL and schema failures propagate, and
  cancellation still runs the generator's cleanup.
- **Contract guard.** The Events row is generated from the client mappings,
  not prose, so it now says 2.5 Python only and the C14/C2 counts are asserted
  while the page is built. The coverage inventory names all 31 shared modules,
  including `lock.rs` and `lock_schema.rs`.
- **Coverage and benchmark.** The native plus Node WASM union pin is now
  **8,650/8,650 lines and 1,332/1,332 branches** on the fix sources;
  `channel.rs` is **277/277 lines and 26/26 branches**. The wheel and native
  benchmarks use the same 10,000 publish and 1,000 live-message workloads;
  artifact hashes are in the raw JSONL.

## 8. Out of scope and exact limits

Browser binding, CLI, REST server, remote client, sync facade, `events`,
durable cursors, network replay, backpressure and any change to the 2.5
package. A row stamped earlier than a listener's cursor by a 2.5 or external
writer, or by a backward wall-clock jump, can still be missed: the writer lock
fixes the concurrent-commit case, not arbitrary clock skew. The
late-registration differential covers a row the 2.5 poller had already passed
through a sentinel on another channel, not every late-registration boundary.
Cross-process delivery remains bounded by the 100 ms poll; same-process
publish wakes the waiter without that timer, subject to task scheduling.
