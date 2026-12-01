---
number: 84
title: "Port the events motor to the 3.0 Rust core: attach, detach, emit, manager on/off and the wheel boundary"
state: open
labels:
- enhancement
---

# Port the events motor to the 3.0 Rust core

## 1. Summary

Port the events modality to the 3.0 shared Rust core (`spike/dict`): the three
released operations (`attach`, `detach`, `emit`), the `Event` envelope and
`EventHandler.off()` semantics, the `events()` factory and its
transaction-scoped form, and the Python wheel adapter needed to prove parity.
The bus keeps the released `__beaver_pubsub_log__` table and the
`__events_<topic>__` channel namespace, so a 2.5 file and a 3.0 file exchange
events unchanged.

Bounded scope: the Rust engine, the Python wheel binding, synthetic
differential tests at both public boundaries, an installed-2.5 exchange, a
two-process test, a benchmark, and the manager `on`/`off` portal. Automatic
mutation events (`@emits` in 2.5) are enumerated below as the next integration
row rather than half-wired: wiring them is a cross-modality change with its
own matrix and its own PR.

No schema change, no 2.5 release, no browser/CLI/server/remote binding.

## 2. Why now

The contract inventory lists events as the last manager in the C2 group with no
3.0 counterpart: three operations, a released table and a process-local
delivery loop. Graph, lock and channel are ported. Events sits directly on the
channel hub, so it is the cheapest remaining C2 manager and the one that
proves the hub's fan-out can carry an envelope, typed payloads and callbacks
without a second transport.

## 3. Reference behaviour, measured on installed 2.5.0

Probes ran against `beaver-db==2.5.0` on fresh files. Every wait was bounded
and polled, never a fixed sleep used as evidence.

- **Envelope.** `emit` publishes one channel message on
  `__events_<topic>__`. The payload text is
  `{"id": <uuid hex>, "event": <name>, "payload": <value>, "timestamp": <float>}`
  (`beaver/interfaces.py:44`). A dictionary's bus is
  `__events_dict:<name>__`; the topic is `<manager>:<name>`
  (`beaver/manager.py:46`). The channel row has its own timestamp, later than
  the envelope's.
- **Factory and identity.** `db.events("x") is db.events("x")` and
  `db.dict("x") is db.dict("x")` are both true (the singleton cache). A bus is
  created on first use; `attach` starts the dispatch task before returning.
- **Attach.** Registering the same callable twice leaves one registration
  (`callback not in list`). Two `EventHandler`s point at that one entry; either
  `off()` removes it and a second `off()` is a no-op. A bound method used for
  `attach` and a fresh `obj.method` for `detach` compare equal and detach it.
- **Multiple handlers.** Sync callbacks run inline in registration order; an
  async callback is scheduled as its own task, so it runs after the inline
  ones. One event reaches each registered callback once.
- **Attach/emit readiness.** `attach` only schedules the dispatch task; the
  channel subscription is registered when the task first runs. In a tight
  attach→emit loop the race exists even though 40/40 rounds delivered on an
  idle host. The 2.5 unit test hides it with two 100 ms sleeps
  (`tests/unit/test_events.py:56-69`), which is the nondeterminism this slice
  removes.
- **Detach.** `detach` removes the first equal callable; an unknown event or
  callable is a no-op. `EventHandler.off()` remembers `_closed` and is
  idempotent; if the manager was collected the weak reference makes `off()` a
  silent no-op (`beaver/events.py:28-43`).
- **Failure isolation.** A sync callback that raises kills the dispatch task:
  the exception surfaces as the task's result, later events are not delivered,
  and a second registered callback in the same event is never called. An async
  callback that raises leaves the bus alive; Python reports *Task exception was
  never retrieved* and later events still arrive. A payload that fails the
  typed model kills the dispatch task the same way as a sync exception.
- **Self-detach and reentrant writes.** An async callback may write another
  manager and emit further events; both completed. A sync callback cannot
  await, so detaching from inside one needs a scheduled task, which runs after
  the current dispatch iteration.
- **No replay.** An event emitted before the first `attach` stays in the
  channel history and is never delivered to the later listener.
- **Transactions.** `emit` is `@atomic` and its publish joins an outer
  transaction. On 2.5 the poller shares the writer's connection: a same-process
  listener saw the uncommitted event before commit. A rolled-back event was
  removed from the table; whether a listener saw it before the rollback
  depended on the 100 ms poll boundary (the probe saw nothing after the
  rollback because the poller had already advanced).
- **DB close.** 2.5 cancels event dispatch tasks and stops the pub/sub engine
  (`beaver/core.py:470-484`, issue #47). A user's own channel iterator is not
  cancelled by `close()`.
- **Two handles and two processes.** A listener in one handle receives events
  published through another handle or process on the same file, once committed.
- **Typed payloads.** `db.events(name, model=User)` validates the envelope on
  read; the emit side does not validate.
- **Automatic mutation events.** `@emits` fires a second transaction after the
  mutation commits. Measured names and payloads:

  | manager | 2.5 method | event | payload |
  |---|---|---|---|
  | dict | `set` | `set` | `{"key": key}` |
  | dict | `delete` | `del` | `{"key": key}` |
  | dict | `clear` | `clear` | `{}` |
  | list | `push` | `push` | `{}` |
  | list | `prepend` | `prepend` | `{}` |
  | list | `insert` | `insert` | `{"index": index}` |
  | list | `set` | `set` | `{"index": index}` |
  | list | `delete` | `del` | `{"index": index}` |
  | list | `pop` | `pop` | `{}` |
  | list | `deque` | `deque` | `{}` |
  | list | `clear` | `clear` | `{}` |
  | queue | `put` | `put` | `{}` |
  | queue | `get` | `get` | `{}` |
  | log | `log` | `log` | `{"data": data}` |
  | log | `clear` | `clear` | `{}` |
  | blob | `put` | `put` | `{"key": key}` |
  | blob | `set` | `set`, then `put` | `{"key": key}` twice (set composes put) |
  | blob | `delete` | `del` | `{"key": key}` |
  | blob | `clear` | `clear` | `{}` |
  | docs | `index` | `index` | `{}` |
  | docs | `drop` | `drop` | `{"target": str(id_or_document)}` |
  | vectors | `set` | `set` | `{"id": id}` |
  | vectors | `delete` | `delete` | `{"id": id}` |
  | graph | `link` | `link` | `{"source": s, "target": t, "label": l}` |
  | graph | `unlink` | `unlink` | `{"source": s, "target": t, "label": l}` |
  | channel | `publish` | `publish` | `{"payload": payload}` |
  | channel | `clear` | `clear` | `{}` |
  | sketch | — | none | none |

  The decorator emits only when the manager's event bus has already been
  created, so a mutation with no listener writes no event row
  (`beaver/manager.py:216-225`). A failure while emitting is swallowed.

## 4. What ships

- `spike/dict/src/events.rs`: `Events` over the shared `Owner` path
  (database or transaction) wrapping the existing `Channel`; `EventRecord`;
  `EventStream`; `Database::events(topic)` and `Session::events(topic)`. The
  channel name is `__events_<topic>__`; the envelope is validated on emit and
  parsed on delivery. No new table and no schema change.
- `spike/dict/src/python/events.rs`, `Db::events`, `Tx::events` and the
  `beaver_spike` wrapper (`Event`, `EventHandler`, `AsyncBeaverEvents`,
  `db.events()`).
- Manager `events`, `on` and `off` on every ported wrapper class, with the
  released topic names and a per-database bus cache so two handles for one
  manager share one bus.
- Rust unit, integration, multi-process and installed-2.5 exchange tests; a
  wheel suite; a differential test that runs each deterministic scenario
  against `beaver` 2.5.0 and `beaver_spike` and compares the observable result.
- A synchronization helper in the released `tests/unit/test_events.py` so
  attach and detach wait on the subscription instead of sleeping.
- Event modules in the shared-core coverage manifest, with re-rolled line and
  branch counters.
- A repeatable native benchmark and a released-wheel comparison with artifact
  provenance.
- Contract-matrix rows for the events rows, with the wheel evidence and the
  Rust mapping changed from 0 to 3.

## 5. Decisions and deviations

- **Committed-only.** The bus reads through the normal connection lock, so a
  listener sees an event after its transaction commits, never an uncommitted
  one. A rollback publishes nothing. An `attach` that must start the listener
  inside an open transaction is refused loudly, as `channel.listen` already
  is; registering another callback on an already-live bus is allowed. 2.5's
  same-connection poller
  could leak uncommitted events; that is a defect, not a contract.
- **attach is ready when it returns.** `attach` awaits the channel
  subscription before returning. An `emit` after `await attach(...)` is
  therefore deliverable without a sleep. This fixes the released race at the
  3.0 boundary; the 2.5 test is synchronized separately.
- **Per-callback failure isolation.** A raising sync callback is reported
  through the event loop's exception handler and the dispatch loop continues.
  A raising async callback is wrapped the same way. A malformed envelope or a
  payload that fails the typed model is reported and skipped; the next event is
  still delivered. 2.5 killed the whole bus on the first sync callback or
  validation error. This is a deliberate deviation, recorded here and in the
  differential test, because one consumer's bug must not silence every other
  consumer.
- **Snapshot the handler list.** Dispatch iterates a copy, so a callback that
  detaches itself or another handler does not skip the next entry.
- **Envelope built in Python.** The released `id` is a UUID hex and the
  envelope `timestamp` is Python's `time.time()`; keeping construction in the
  wrapper preserves both fields exactly and lets 2.5 and 3.0 exchange rows. Rust
  validates and transports; it never invents an id.
- **Unbounded queue, local-only, no replay.** Inherited from the channel slice
  (#81, #83). A slow consumer grows memory; the bus never crosses a wire; an
  event emitted before `attach` is history, not delivery.
- **The `EventHandler` weak reference is kept.** A handler whose bus was
  dropped cannot resurrect it; `off()` is a no-op, as in 2.5. The bus itself is
  owned by the database cache, so ordinary handlers stay live.
- **No automatic mutation events in this slice.** They are a cross-modality
  integration: each ported manager's mutation must emit after its own commit,
  with the exact names and payloads in the table above, and `blob.set` must
  keep the released double emission. Doing them here would double the diff and
  the test matrix without making the motor itself more correct. The table is
  the specification for the follow-up; nothing is silently claimed as working.

## 6. Acceptance

- `cargo test --locked --lib` and `--tests` green; the events reference tests
  run against installed 2.5.0.
- The wheel suite covers: factory shape, attach/emit with sync and async
  callbacks, typed and untyped payloads, duplicate attach, detach and `off`
  idempotence, multiple handlers and order, attach-then-emit without a sleep,
  self-detach, reentrant write and emit, no replay, two handles, two
  processes, transaction commit and rollback, database close with a blocked
  listener (no pending tasks, no delivery after close), and a raising callback
  that leaves the bus alive.
- The differential test compares installed 2.5 and 3.0 on the deterministic
  scenarios and finds no difference; the failure-isolation scenario is asserted
  as the recorded deviation (2.5 dies, 3.0 survives).
- The exchange test alternates 2.5 and 3.0 over one file, proves events in both
  directions and byte-compares the unrelated dict/list/log rows; the file ends
  with `PRAGMA integrity_check = ok`.
- The two-process test attaches in one process and emits in the other.
- The coverage gate pins the exact line and branch union with `events.rs`
  included.
- `make contract-check` passes with the events rows showing wheel and Rust
  evidence.

## 7. Out of scope and exact limits

- Automatic mutation events: the table in §3 is the complete remaining
  integration list, one row per manager method. Until that follow-up lands,
  `manager.on("set", ...)` receives `manager.events.emit("set", ...)` but a
  `manager.set(...)` does not emit.
- Browser, CLI, REST server, remote client and the sync facade. Issue #48
  (sync `off()` returns an unawaited coroutine) remains open; the 3.0 wheel is
  async-only.
- Durable cursors, replay, backpressure and network delivery.
- The wall-clock registration boundary from #83 applies unchanged: a backward
  clock step can miss a row stamped behind a subscription or replay a row
  stamped ahead of it; an external writer's clock counts. The writer lock does
  not remove clock skew.
- Cross-process delivery is bounded by the channel's 100 ms poll; same-process
  publish wakes the waiter immediately.
