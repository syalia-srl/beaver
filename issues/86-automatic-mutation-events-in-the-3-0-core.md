---
number: 86
title: "Automatic mutation events in the 3.0 core: the @emits matrix, atomic commit and the bus activation boundary"
state: open
labels:
- enhancement
---

# Automatic mutation events in the 3.0 core

## 1. Summary

The events slice (#84, #85) ported `attach`, `detach`, `emit` and the manager
`events`/`on`/`off` portal, but a mutation still did not notify anyone: 2.5's
`@emits` decorator had no counterpart in the shared Rust core. This slice adds
it in the shared paths, so Rust, the Python wheel and a future browser client
observe the same automatic events, with the same names, payloads, order and
duplicates, on the released `__events_<topic>__` channel.

The event row is appended in the mutation's own SQL transaction. A commit
publishes both; a rollback removes both. No callback runs while SQLite's write
lock is held. An automatic event never uses `Channel::publish`, so it cannot
trigger another automatic `publish` event and cannot build a storm. A
mutation with no open bus writes no row, which is 2.5's `_event_manager is not
None` gate; opening `manager.events` in any process enables the rows, and that
is the only cross-process fact 2.5 had.

No schema change. The bus, the channel name and the envelope are #84's.

## 2. Reference behaviour, measured on installed 2.5.0

`plans/contract/probe_auto_events.py` runs 60 cases against installed 2.5.0
and against the 3.0 wheel on fresh files, opens the manager's bus, performs the
public operation and reads the event rows in order. Envelope ids and wall
clocks are checked for shape (32 lowercase hex, float seconds), not compared.

The measured matrix corrects three rows in #84 and adds one that the section 3
table omitted:

| manager | 2.5 operation | events, in order | payload |
|---|---|---|---|
| dict | `set` twice | `set`, `set` | `{"key": k}` |
| dict | `delete` / `pop` of a live key | `del` | `{"key": k}` |
| dict | `pop` missing / `delete` missing | none / raises | — |
| dict | `clear`, empty or not | `clear` | `{}` |
| list | `push`, `prepend` | `push`, `prepend` | `{}` |
| list | `insert(0, x)` on a nonempty list | `prepend`, then `insert` | `{}`, `{"index": 0}` |
| list | `insert(5, x)` past the end | `push`, then `insert` | `{}`, `{"index": 5}` |
| list | `insert(i, x)` in the middle | `insert` | `{"index": i}` |
| list | `set`, `delete` valid | `set`, `del` | `{"index": i}` |
| list | `pop` / `deque`, empty or not | `pop` / `deque` | `{}` |
| list | `clear` | `clear` | `{}` |
| queue | `put`, `get` | `put`, `get` | `{}` |
| queue | `get` on empty | raises, no event | — |
| queue | `clear` | none | — |
| log | `log` twice | `log`, `log` | `{"data": data}` |
| log | `clear` | `clear` | `{}` |
| blob | `put` | `put` | `{"key": k}` |
| blob | `set` | **`put`, then `set`** | `{"key": k}` twice |
| blob | `delete` / missing | `del` / none, raises | `{"key": k}` |
| blob | `clear` | `clear` | `{}` |
| docs | `index`, update | `index` each time | `{}` |
| docs | `drop(id)` | `drop` | `{"target": "x"}` |
| docs | `drop(Document)` | `drop` | `{"target": "id='x' body={...}"}` |
| vectors | `set`, update | `set` | `{"id": id}` |
| vectors | `delete` present | `delete` | `{"id": id}` |
| graph | `link`, `link` again | `link`, `link` | `{source, target, label}` |
| graph | `unlink` present or missing | `unlink` | `{source, target, label}` |
| channel | `publish` | `publish` | `{"payload": payload}` |
| channel | `clear` | `clear` | `{}` |
| the five data batch scopes | `batched()` flush | none | — |

The six `load()` imports compose the decorated methods per item. Measured on
both sides, with a bus open:

| manager | `load` overwrite | `load` append |
|---|---|---|
| dict | `clear`, `set`, `set` | `set`, `set` |
| list | `clear`, `push`, `push` | `push`, `push` |
| queue | `put`, `put` (its `clear` has no event) | `put`, `put` |
| log | `clear`, `log`, `log` | `log`, `log` |
| blob | `clear`, `put`, `put` | `put`, `put` |
| docs | `index`, `index` (its `clear` has no event) | `index`, `index` |

Three facts the old table did not state:

- `blob.set` publishes `put` first and `set` second. It composes the decorated
  `put`; it is not the other order.
- `list.insert` inherits the event of the method it composes at either end:
  `prepend`+`insert` at or before the head, `push`+`insert` at or past the tail.
- `dict.pop` has no decorator of its own; a live key reaches `delete` and
  publishes `del`, while an expired key is removed by the read path and
  publishes nothing. `docs.drop(Document)` carries `str(document)`, not its id.

Failed calls publish nothing because the decorator emits after the method
returns. The five data batch scopes (dict, list, blob, log, docs) bypass the decorated
methods and publish nothing even though the same `set`/`push`/`put`/`log`/
`index` would; sketch has no mutation event in 2.5. A mutation with no bus
writes no row; a bus opened without any callback does write rows. A `load()`
that fails publishes none: 3.0 parses and writes inside one transaction, so an
overwrite's `clear` and every earlier item roll back with the rejected record.

## 3. What ships

- `spike/dict/src/events.rs`: the topic/activation gate (`Topic`), the
  internal `AutoEvent`, the exact 2.5 envelope builder (UUID4 hex id, float
  timestamp) and the in-transaction writer.
- `spike/dict/src/channel.rs`: the process-local activation set on the hub and
  `append_now`, a row append that takes its timestamp under the writer lock.
- `spike/dict/src/operation.rs`: `Owner::operate_notify` and
  `operate_notifying`, which run the mutation closure and append its events in
  one transaction, then wake same-process subscribers after the commit.
- The ported managers: dict `set`/`delete`/`pop`/`clear`; list
  `set`/`delete`/`push`/`prepend`/`insert`/`pop`/`deque`/`clear`; queue
  `put`/`get`; log `log`/`clear`; blob `put`/`set`/`delete`/`clear`; docs
  `index`/`drop`; vectors `set`/`delete`; graph `link`/`unlink`; channel
  `publish`/`clear`.
- The six atomic `load()` paths (`Dictionary::import`, `List::load`,
  `Queue::load_raw`, `Log::load_raw`, `Blob::load_raw`, `Docs::load_raw`)
  append the same ordered notices inside the import transaction. Blob's
  `.batched()` scope moved to a silent `write_batch_raw`, so it does not inherit
  the import events.
- `vectors.delete` now matches 2.5: an absent id is a successful no-op that
  still publishes `delete {"id": ...}`. The earlier port raised `Error::Missing`
  only because its coverage tests pinned that incidental behavior; the vectors
  design never required it.
- The Python bus creation path marks the topic in the native hub, including a
  bus created before `connect()`. The docs adapter passes the 2.5 `target` text
  for a dropped `Document`.
- The Rust integration suite: the full matrix, the six load paths,
  duplicates, no-ops, batch silence, transaction commit/rollback, listener
  delivery, storm bound, and installed-2.5 mixed clients in both directions,
  including the six-type load exchange, plus the cold-writer baseline.
- The wheel suite: `manager.on`/`off` for all nine managers, duplicates,
  failures, batch silence, commit/rollback, two handles, load events with a
  typed manager and a cached callback, malformed loads, and mixed 2.5 clients
  in both directions plus the cold-writer baseline.
- `plans/contract/probe_auto_events.py`, the executable 72-case oracle, and
  `tests/test_auto_events_differential.py`, which runs it against installed
  2.5 and the wheel and asserts exact parity.

## 4. Decisions

- **Committed-only, atomic.** The event row is inserted in the mutation's
  transaction. 2.5 emitted after the mutation committed and could still leak
  the row to its same-connection poller when an outer transaction was open:
  measured, a 2.5 listener saw `{"key": "a"}` before a rollback. 3.0 publishes
  after commit only and a rollback publishes nothing. This is the same
  committed-only decision #84 made for `emit`, now applied to the automatic
  path.
- **Activation is the bus, not a live callback.** 2.5 wrote an event when the
  manager's bus had been created (`beaver/manager.py:216-225`), even with no
  callback attached. `Topic` reproduces that boundary with one set lookup.
  Measuring the alternative matters: a live-subscription gate would write
  fewer rows than 2.5 and would still not see another process's listener.
- **Process-local activation is the released cross-process limit.** A writer
  that never opens the manager's bus writes no row, so a listener in another
  process receives nothing. Both 2.5 and 3.0 do this; the Oracle and the
  mixed-client tests assert it for both. A writer that opens the bus, even
  with no callback, writes the row and another process receives it after its
  poll. Fixing the cold case would need a persisted subscription record, a
  schema addition and crash cleanup; it is not invented here.
- **No callback under the write lock.** The manager writes one channel row and
  returns. The hub wakes after the transaction; dispatch happens in the reader,
  under no SQLite lock. A slow or reentrant callback cannot hold a writer.
- **No automatic `publish` event for an automatic event.** 2.5 routed an
  automatic event through `Events.emit`, which is a channel publish. If a user
  had also subscribed to the bus channel's own `publish` events, that emit
  would have published another event. 3.0 writes the envelope row directly, so
  a bus listener receives `set`, not an extra `publish`, and a publish
  subscriber is bounded to one level. The storm test asserts the bound.
- **Batch paths stay silent; imports publish the released per-item events.**
  `.batched()` scopes are raw SQL in 2.5; they remain raw here, including
  blob's new silent batch path. `load()` is not a batch: 2.5 called the
  decorated method per item, so 3.0 writes those notices inside the one import
  transaction. The import stays atomic; a rejected record publishes none.
- **The automatic payload is independent of the manager value model.** Dict
  and blob carry the key, list and queue carry `{}`, docs carries `{}`, and log
  carries the stored JSON value under `data`. A typed manager's import
  serializes the value for storage but the notice never embeds the model or its
  repr. This is why a typed-manager import with an untyped bus delivers the
  plain 2.5 payload; 2.5's typed bus also rejected those payloads against the
  value model, so that limitation is inherited, not introduced.
- **Raw non-JSON text stores its row and publishes no event.** 2.5 always had
  a Python value to put in `{"data": value}`. A Rust `append_raw` or
  `publish_raw` that is not JSON has no faithful payload; the row is stored as
  before and the event is skipped rather than represented as a string.

## 5. Measured differences

The 72-case oracle matches installed 2.5.0 exactly: channels, events, payloads,
order, duplicates, failure status, and the envelope id and timestamp shapes.
The former `vectors.delete.missing` difference is resolved in 3.0's favor of
the 2.5 public behavior, with a Rust test and a wheel test.

Two 2.5 defects are not reproduced: the uncommitted auto-event leak above, and
the same-connection poller behavior #84 already recorded for manual `emit`.

## 6. Gaps and limits

- **`load()` is still atomic, unlike 2.5.** The per-item events now match, but
  a rejected import rolls back all rows and all events, while 2.5 had already
  cleared and emitted for the prefix it processed. The atomic import is the
  agreed 3.0 contract; the oracle does not compare partially applied imports.
- **Typed manager buses.** A manager created with a value model whose own
  `events` bus validates payloads against that model cannot deliver the
  released automatic payloads, in 2.5 or 3.0. Loading through a typed manager
  with an untyped bus is covered; changing the bus model is a separate contract
  decision.
- **Cross-process cold writer.** As in 2.5, no bus in the writer means no row
  for a listener in another process. Activation is not persisted.
- **Delivery latency.** Cross-process delivery still has the channel's 100 ms
  poll; same-process delivery is woken after commit (and after an outer
  transaction commits, at the next poll, as any transaction-scoped channel row
  is).
- **Browser client.** There is no JS events binding yet; the emission lives in
  the shared core, so a future binding gets it without a second transport.
- **No replay, unbounded local queue.** Inherited from #84/#81. A slow consumer
  accumulates memory.

## 7. Acceptance

- The 72-case oracle matches installed 2.5.0 exactly; every event has the 2.5
  envelope shape. The six `load()` paths match on names, order and payload.
- `cargo test --locked --test events` passes the new automatic-event and
  mixed-client cases; the seven installed-2.5 cases run with
  `REFERENCE_PYTHON` pointed at 2.5.0.
- The wheel suite passes `tests/test_auto_events.py` and
  `tests/test_auto_events_differential.py`.
- A rollback leaves neither the mutation nor its event; a commit publishes
  both; a listener inside an outer transaction sees nothing until commit.
- A cold writer writes no event row; an opened bus with no callback does.
- A rejected `load()` writes neither rows nor events; a committed load writes
  both; a rolled-back load writes neither.
- Deleting an absent vector succeeds and publishes `delete {"id": ...}`, as in
  2.5.
- The storm test shows one automatic event per mutation and at most one
  `publish` event for a user emit, with no recursive growth.
- No schema change; a 2.5 process reads the 3.0 envelope and a 3.0 process
  reads the 2.5 envelope in the mixed-client tests.
