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
  parsed on delivery. No new table and no schema change. The public callback
  lifecycle is the Rust surface:
  `attach(event, callback) -> EventHandler`, `EventHandler::off` (idempotent),
  `detach`, `emit(event, &payload) -> EventRecord`, `emit_raw`, `dispatch()`
  (the driver future), `close`, `set_failure_handler` and `failures`. Two
  `db.events(topic)` handles share one registry through a weak per-database
  cache; the low-level `EventStream` stays separate and unchanged for a host
  with its own dispatcher.
- `spike/dict/src/python/events.rs`, `Db::events`, `Tx::events` and the
  `beaver_spike` wrapper (`Event`, `EventHandler`, `AsyncBeaverEvents`,
  `db.events()`). Closing a bus is enforced: `emit` refuses with
  `SessionClosedError` before it reaches the connection, so no row is written
  after `close()`.
- Manager `events`, `on` and `off` on every ported wrapper class, with the
  released topic names and a per-database bus cache so two handles for one
  manager share one bus. The manager bus is untyped: its payloads include the
  automatic mutation metadata, which is not the manager's value model.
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
  detaches itself or another handler does not skip the next entry. The Rust
  `EventHandler::off` is synchronous and idempotent, so a sync callback can
  detach itself directly.
- **Envelope built by the host or by Rust.** The wheel still builds the
  released envelope in Python (`uuid.uuid4().hex`, `time.time()`), so its text
  matches 2.5 byte for byte. The Rust ergonomic `emit` builds the same fields:
  a version-4 UUID hex and a wall-clock float. The installed-2.5 exchange
  reads both back and checks the id shape and the float timestamp. `emit_raw`
  keeps a caller's envelope text unchanged and only validates it. On read, a
  missing `id`/`timestamp` gets the released pydantic defaults and a present
  value of the wrong type is an error, as it is for the released reader.
- **The bus is a handle plus a driver future.** `dispatch()` is not spawned
  inside the engine: it compiles the same on native and WASM and leaves the
  runtime choice to the host (the Python wheel keeps its own asyncio
  dispatcher over `EventStream`). The driver holds a weak reference, refuses a
  second driver, and a cancelled driver closes the bus so a subscription
  cannot queue rows nobody reads. A callback never runs under the connection
  lock or the registry lock.
- **A closed bus writes nothing.** `close()` is terminal for the bus:
  `emit`/`emit_raw`/`attach` return `Error::BusClosed` (the wheel raises
  `SessionClosedError`), and a subsequent `db.events(topic)` starts a fresh
  bus. This is measured on both boundaries; the first wheel wrote a row after
  `close()`.
- **A manager bus is untyped.** It carries both the user's custom events and
  the automatic mutation metadata (`{"key": key}`, `{"index": index}`). The
  value model is not the event payload schema: 2.5 passed `_model` into the
  manager bus and a typed manager's `on("set")` listener died on the first
  mutation payload (`Event[User]` rejected `{"key": "alice"}`), and the first
  3.0 wheel skipped those events. Typed payloads stay on an explicit
  `db.events(name, model=User)` bus.
- **Unbounded queue, local-only, no replay.** Inherited from the channel slice
  (#81, #83). A slow consumer grows memory; the bus never crosses a wire; an
  event emitted before `attach` is history, not delivery.
- **The `EventHandler` weak reference is kept.** A handler whose bus was
  dropped cannot resurrect it; `off()` is a no-op, as in 2.5. The bus itself is
  owned by the caller's handle (the cache is weak), so ordinary handlers stay
  live while the handle does.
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
  listener (no pending tasks, no delivery after close), a raising callback
  that leaves the bus alive, a typed manager's `on("set")` accepting the
  metadata payload, and `emit` after `close()` refusing without a row.
- A Rust consumer imports only `beaver_dict` and implements no registry:
  `tests/events_lifecycle.rs` covers ready registration before the driver,
  snapshot dispatch with self-detach and detach-another, callback error and
  panic isolation with the failure handler, closed-bus refusal with an
  unchanged row count, typed payload round trip and `payload_as`, raw-envelope
  defaults, committed-only transactions, two handles sharing one registry,
  reentrant emit without the connection lock, no replay, driver drop and
  cancellation, and the single-driver rule.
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
  integration list, one row per manager method. The handoff contract for that
  slice is §8. Until that follow-up lands, `manager.on("set", ...)` receives
  `manager.events.emit("set", ...)` but a `manager.set(...)` does not emit.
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

## 8. Handoff contract for the automatic-mutations slice

This is the contract the follow-up worker implements `@emits` against. It must
not change the motor, the wheel's manager portal or the payload rules.

1. **The manager bus stays untyped.** `_EventsMixin.events` returns
   `self._db.events(f"{kind}:{name}")` with no `model`. Do not pass `_model`
   again. Mutation payloads are metadata (`{"key": key}`, `{"index": index}`,
   `{"data": data}`, `{"source": s, "target": t, "label": l}`, ...), not the
   manager's value model; a typed validation of those payloads is the defect
   this slice fixes. A caller who wants typed payloads uses
   `db.events(name, model=User)` explicitly.
2. **Trigger only after the portal is requested.** 2.5 emits only when
   `self._event_manager is not None`, i.e. after `manager.events`/`on` was
   accessed at least once. A standalone `db.events("<kind>:<name>")` does not
   arm a manager in 2.5. The manager should set a per-manager flag in the
   `events` property (for example `self._events_requested = True`) and emit
   only when it is set. Do not emit for every mutation just because the bus
   cache exists; that starts a bus and writes rows for managers nobody
   listens to.
3. **Emit after the mutation commits.** No event emission inside the
   mutation's own transaction: the bus is committed-only, and a row emitted
   inside a rolled-back transaction would be lost while a same-handle listener
   could not see it. A second step after commit is 2.5's shape.
4. **Use the released names and payloads.** The §3 matrix is complete: one
   row per manager method, including `blob.set`'s `set` then `put` double
   emission. A mutation that is not in the matrix emits nothing.
5. **Swallow emission failures.** 2.5 wraps the emit in `try/except`. A bus
   that is closed, a database that is closing or a failed write must not make
   the mutation fail. The bus's closed policy (below) raises before writing,
   so the wrapper must catch it.
6. **Do not emit on a closed bus.** `AsyncBeaverEvents.emit` raises
   `SessionClosedError` after `close()` and writes no row; the manager wrapper
   catches and ignores that, exactly as it ignores any other emission failure.
7. **Leave the motor alone.** Do not edit `_EventsMixin.events`,
   `AsyncBeaverEvents`/`EventHandler`, `src/events.rs`, `src/python/events.rs`
   or the bus cache. Changes to those files belong to this slice or to an
   explicit follow-up.

Automatic-mutation tests should assert: a manager with no listener writes no
`__beaver_pubsub_log__` row; a listener registered with `manager.on("set", ...)`
receives `{"key": ...}` (a raw dict, not the value model); `blob.set` produces
the two released events; a rolled-back mutation emits nothing; and a closed
bus raises and leaves the row count unchanged.

## 9. Verification handoff

The events coverage measured for #85 (`86/86` lines, `2/2` branches on
`b3a2c27`) does not include this slice. `src/events.rs` grew by the callback
lifecycle, `lib.rs` gained the bus cache and `Error::BusClosed`, and the wheel
gained the closed policy and the untyped manager bus. The combined gate must
re-run the instrumented native and WASM lane (`coverage/log_core.sh`) on the
integrated branch and re-roll the shared-core pin; this branch does not claim a
combined coverage number. The lifecycle tests in `tests/events_lifecycle.rs`
run without instrumented builds, and the contract surface counts were re-rolled
(`EXPECTED_RUST`: 173 manager / 31 factory / 44 helper / 1 free, 249 total).
