# beaver — current status

## 3.0 migration checkpoint · 4 December 2026

**Release status: paused during client acceptance.** The last integrated commit is [638f8e0](https://github.com/syalia-srl/beaver/commit/638f8e033532020cf0baeaa10cd9be1a35190c83). Draft [#143](https://github.com/syalia-srl/beaver/pull/143) preserves the partial JavaScript HTTP client. The tested packages carry release-candidate versions. Final release approval, tagging and registry publication are outstanding.

| Location | Delivered | Evidence |
|---|---|---|
| `main` · Rust storage and file compatibility | Native 1.x copy migration, compact migrated list keys, manager locks, local SQL, durable pubsub ordering, backup/checkpoint/restore, legacy format guards and vector/sketch fixes. | [Migration](https://github.com/syalia-srl/beaver/pull/91), [backup and restore](https://github.com/syalia-srl/beaver/pull/104), [format and vectors](https://github.com/syalia-srl/beaver/pull/107), [sketch flush](https://github.com/syalia-srl/beaver/pull/110). The measured native + Node WASM union covers 10,447 lines and 1,568 branch outcomes in 33 shared Rust modules. [Coverage run](https://github.com/syalia-srl/beaver/actions/runs/47368811803) |
| `main` · Python, Rust and CLI | Local async/sync Python, authenticated HTTP service, Python and Rust remote clients, installed CLI. The wire exposes 56 operations over 47 paths. Graph, lock, channel and events have 21 explicit local-only decisions. | The external Rust consumer exercised all 56 operations against the installed server. The installed CLI was exercised locally and over HTTP. [Rust](https://github.com/syalia-srl/beaver/pull/139), [CLI](https://github.com/syalia-srl/beaver/pull/137), [C2 refusals](https://github.com/syalia-srl/beaver/pull/135) |
| `main` · candidate packaging and local JavaScript | RC wheel, crate and npm package. Clean Python installs verified with and without extras. Local JavaScript uses a dedicated browser worker with OPFS. | [Retained-package CI](https://github.com/syalia-srl/beaver/actions/runs/47395913608) tested C9 against the exact CPython 3.12 Linux x86_64 wheel, the crate consumer and a clean npm install in Chromium. [Packaging fix](https://github.com/syalia-srl/beaver/pull/141) |
| Draft #143 only · remote JavaScript | `beaver-db/remote` uses fetch independently of WASM. The branch implements **24 of 56 wire operations**: dictionary 8, list 11, queue 5. | At [aeec53a](https://github.com/syalia-srl/beaver/commit/aeec53adf585b3a31adea597356dc7d9c23492d9), Node packed and installed the branch tarball and drove a real installed Python server. The test passed for all three families, including typed failures, local-only refusals and abort. Remote Chromium acceptance and independent PR approval remain pending. |

### Resume from this draft

1. **Finish the JavaScript HTTP client.** The 32 remaining wire operations are log (5), sketch (4), blob (10), documents (7) and vectors (6). Include document query construction, the local predicates/refusals and the 21 C2 decisions. Run the exact retained npm tarball in Node and Chromium against the installed server. Check authentication, read-only failure, cancellation and reuse, persisted data shared with the other clients, and browser origin requirements. [#142](https://github.com/syalia-srl/beaver/issues/142)
2. **Reconcile the cross-client contract.** Verify which public Python protocol/manager imports ship, document any remaining differences, and close the local/remote/browser/CLI matrix with evidence for each claimed behavior. The inventory currently records 456 rows (162 executed, 33 enumerated, 261 planned). Those are inventory statuses, not a count of failing operations. [Transport and clients](https://github.com/syalia-srl/beaver/issues/125) · [Inventory](plans/2026-11-30-beaver-3.0-contract-inventory.html)
3. **Finish the executable 3.0 book.** Verify the Python, Rust and JavaScript examples and the web, PDF and embedded offline editions against the candidate packages. [#54](https://github.com/syalia-srl/beaver/issues/54)
4. **Run final acceptance on one release revision.** Identify the supported platforms, build the release artifacts, verify their digests from clean installs, run the interoperability and failure matrix, and record independent acceptance before cutting the release. Current wheel evidence is for CPython 3.12 on Linux x86_64. The compact-key migration improves copied lists; ordinary runtime appends still have the growth issue tracked in [#92](https://github.com/syalia-srl/beaver/issues/92).

To repeat the branch check, set `BEAVER_PYTHON` to an interpreter outside the checkout with the 3.0 candidate wheel and its remote dependencies installed. From the repository root:

```bash
BEAVER_PYTHON=/path/to/venv/bin/python node spike/dict/tests/js_remote_dict.mjs
```

## Historical status

The sections below retain the earlier 2.5 and 3.0 development snapshots.

Full release plan: `vault/Atlas/Architecture/2026-05-15-beaver-v2-release-plan.md` in the workspace.

## The 3.0 core (Rust, `spike/dict`)

The next engine is one Rust crate under `spike/dict`, with SQLite and the
shared core compiled for native, Python and WASM. It is built beside the 2.5
package, not inside it, and does not change what `pip install beaver-db`
ships today. Modalities ported so far, in order: dict, list, queue, log, blob,
docs, vectors, sketches, graph, locks, channels, events. Specs live in `plans/`.

### Modality parity — 2026-11-30

Eight of the eleven ported modalities share the same surfaces: the Rust core,
the Python wheel, a browser manager, transaction support and the coverage pin.
Graph, lock, channel and events are storage slices so far: Rust, the Python
wheel, transaction support and the coverage pin, with the browser binding still
to come.
Vectors gained the browser manager and a transaction scope, and `tx.use()`
adapts a manager created outside a transaction for every modality, sketches
included. `.batched()` covers dict, list, log, blob, docs and sketches in
Python and in the browser. Of the 2.5 consumer surface (#36), dict, list,
queue, log and sketch are exposed; blob, docs, vectors and graph are the next four.
`dump`/`load` stay out of scope for vectors and sketches, as they were in 2.5.

### 1.x archives — native copy migration

`spike/dict/src/migrate.rs` writes a genuine 2.5 copy of a 1.x archive without
the 2.5 Python engine. The source is resolved to one canonical path and read
through one SQLite read-only transaction for both the plan and the copy, so a
live WAL is a coherent snapshot and no `VACUUM INTO` image is written to a
system temporary directory. Sealed media is never inferred from permissions,
symlink location or sidecar sizes: the generic call refuses with recovery
instructions, and `immutable=True` is an explicit writer-free contract that
still refuses a hot journal or non-empty WAL. The destination is written to a
staging file in the destination directory, fsynced, chmodded to the caller's
umask, linked into place with no-clobber, and the parent directory is fsynced.
A cooperative cancellation token is checked at each batch and immediately
before the link; the GIL is released for the whole native call. The async
binding claims its worker Future atomically, observes the executor Future and
drains repeated cancellation to exactly one outcome, so no Future exception or
`InvalidStateError` is left unobserved. A published file whose directory sync
fails raises `PublishedNotDurable`, an `OSError` subclass naming the complete
destination and the recovery rule. The report, dry run, refusals and table
mapping match `beaver.migrate`, including the exact `format_report` text;
`beaver_spike.migrate` exposes the 2.5 names over the Rust functions. The archived-sketch reader truncates a legacy estimate exactly as
2.5 did (999 for the 1,000-member fixture) while a native 3.0 sketch keeps
rounding (1,000). Guide:
[`spike/dict/LEGACY-MIGRATION.html`](spike/dict/LEGACY-MIGRATION.html).

Copied lists are compact. The migration counts each list before it streams the
rows, so `copy_lists` writes a fixed-width run of plain base-62 fractional keys
(`base62(2*62^(w-1) + 1 + 2i)`, even values left free) instead of chaining
`fracdex::between` once per row. No marker, column or `user_version` changes:
installed 2.5 and the 3.0 wheel order and continue the run unchanged. The first
key starts with `2`, no key ends in `0`, and the last key stays below `z`; the
compact-key test checks the predecessor, successor and every adjacent pair, and
the 2.5 exchange test prepends, appends and inserts into a migrated 30,000-row
list. On release wheels at 30,000 rows the copy drops from 2.632 s to 0.050 s,
from 75,015,000 to 90,000 key bytes, from a 5,000-character longest key to 3,
and from a 208 MB to a 1.7 MB destination; at 60,000 rows it drops from 9.999 s
and 300,030,000 key bytes to 0.098 s and 180,000. A three-row list costs 3 key
bytes before and 6 after, since every copied key is two characters; the saving
is on long lists. (`benchmarks/list_migration_cost.py`, `list-migration-cost`
CI lane, run 46940806598, head `b47e0ce`.) The ordered values and the untouched
source are identical on both sides.

The native-only migrator is measured separately from the shared-core union by
`coverage/migrate_core.py`, with a line and branch pin: **835/864 executable
lines and 114/136 branches**. It is not in the native+WASM union because the
module is compiled only for non-WASM targets. The coverage lane also proves the
migration pin can fail, alongside the shared pin, lane-set and source-digest
negative controls. The opt-in fault/provenance lane runs the installed wheel
through a crashed writer's hot journal, a symlinked live WAL, a descriptor held
across `chmod`, a constrained `TMPDIR`, cancellation on both sides of the
publish boundary, SIGKILL, destination aliases and source digests.

### Sketches — ✅ six slices, on `main`

One 64-byte header and one fixed-size blob per sketch in the same SQLite
file, in `sketch_format.rs`, `sketch.rs`, `sketch_schema.rs`,
`sketch_db.rs`, `python/sketches.rs` and the browser binding in `src/web.rs`
and `web/beaver.js`. Two error dials
(`membership`, `count`, each off by name), raw bytes by default and canonical
JSON on request, a flush window of 10,000 addends or one second (whichever
comes first, checked at call start), a revision row so a second process sees
the first's flush, `merge` as OR over the filter and max per register, and a
3.0 upgrade that moves 2.5 rows to `__beaver_sketches_v2__` by name and size.

Builder's decisions, all recorded in the spec's as-built section:

- `count()` is not cached: the core recomputes it in 31 to 33 µs over
  16,384 registers, so there is nothing worth caching.
- A sketch with only `capacity` named keeps both parts at the 1% default;
  naming `membership` or `count` turns the other part off.
- A sketch joins a transaction: its writes go through the session, and a
  rollback puts the arena back as it was, pending addends included, so a later
  add cannot resurrect what the transaction discarded.
- The Python binding returns a flat `stats()` dictionary and the wrapper
  rebuilds the nested `bloom` and `hll` blocks.
- The spec's `error_rate` alias sets both dials in the Python and browser
  wrappers; naming it together with `membership` or `count` is refused.

Measured on one host, a million ids at 1% (`examples/sketches_bench.rs`, raw
runs in `benchmarks/results/sketches-2026-11-30.jsonl`):

| Case | Measured | Target |
|---|---|---|
| add, hashing and bits | 0.96–1.01 µs | ≤ 1 µs |
| add through the manager, 10,000 per flush | 2.16–2.22 µs | ≤ 6 µs amortised |
| add through the file, one commit per add (2.5) | 23 ms | the cost `flush_every=1` brings back |
| contains, with the revision check | 0.85–1.11 µs | ≤ 2 µs |
| false positives at capacity | 1.011% | 1.00% |
| count over 16,384 registers | 31–33 µs | ≤ 100 µs |
| merge of two half-million sketches | 284–440 µs | ≤ 2 ms |
| blob at 1M/1% | 1,214,581 B | 1,214,581 B |
| a million addends end to end | 2.2 s, 100 commits | ≤ 5 s |

Tests: `cargo test --lib` **483 pass, 1 ignored**; the installed wheel lane's
selected Python suite **228 pass, 0 skipped**, and the full `tests/test_*.py` run
**230 pass, 0 skipped**, both with `beaver-db==2.5.0` and `REFERENCE_PYTHON`
set. The evidence lane's narrower adapter selection is **193 pass, 0 skipped**
on the same reference. `cargo test --tests` reports **671 passed, 0 failed, 26
ignored** (22 suites, child workers included: 1 library suite and 21 integration
suites, so the library's 482 tests are not counted twice), and the installed 2.5
reference lane **7 suites, 14 passed**, including the seven event exchanges.
The installed wheel lane built `beaver_dict_spike-0.1.0-cp312-cp312-linux_x86_64.whl`
with SHA-256 `cdd03a19de9be6b4249e31ea7125dc9c9b606cdc81c160df7fc09cfb4ce19687`;
the fault lane built a separate wheel with SHA-256
`8360d47b753f7b058285822630e075c59fbe1585d719b086b99aa75791222bfb`. Its
clean-wheel environment without 2.5 runs **186 selected cases pass, 7 skipped**
and **16 migration fault cases pass**. The whole-wheel hashes differ because
RECORD and the SBOM vary per build; all 18 code payload members are byte-identical,
recorded in `plans/contract/evidence/wheel_payload_comparison.txt`. The shared-core coverage
gate includes the four sketch modules, the two graph modules, the two lock
modules, the two channel modules and `events.rs`. Native covers `graph.rs`
**202/202 lines and 20/20 branches**
and `graph_schema.rs` **53/53 lines and 12/12 branches**. The lock slice adds
`lock.rs` **303/303 lines and 40/40 branches** and `lock_schema.rs` **54/54
lines and 12/12 branches**, on both lanes: the WASM probe creates, excludes and
releases a lock. The native plus Node WASM union pin is **9,935/9,935 lines and
1,502/1,502 branches** in `coverage/log_core.sh` and `coverage/README.md`,
measured on the read-only clients, their extended-code journal mapping, legacy sketch
reads and automatic-event, load, vector and lifecycle sources at `ee094b27d37a4e6b23b3186c0fde522d94506709` on
2026-12-02 (coverage run 46954915289, job coverage; the generated
`evidence/channel_coverage.txt` carries the run, job and source digests).
The channel slice adds
`channel.rs` **304/304 lines and 30/30 branches** and `channel_schema.rs`
**59/59 lines and 12/12 branches**, on both lanes: the WASM probe publishes,
reads, clears and waits on a channel. The events slice adds `events.rs`
**437/437 lines and 48/48 branches**, including the six atomic load imports and the savepoint fault path. A WASM build can keep a
non-dummy coverage record for
an unused inline function while dropping its counter array and its
`__llvm_prf_names` entry, which made `llvm-cov` 22.1.2 reject the whole object
as `malformed instrumentation profile data: function name is empty`; the
collector now prunes exactly those uncounted unnamed records before export.

The browser binding landed as `db.sketch()` in `web/beaver.js` over
`WebSketch` in `src/web.rs`; `tests/sketch_browser.py` exercises it in
Chromium, including `tx.use()` over a sketch created outside the transaction.
The CLI, server and remote client landed as the 2.5 consumer slice (part of
#36), and the `error_rate` alias, transactions and `batched()` are in. Nothing
else is open for sketches; the guide's chapter 12 documents the 3.0 surface
beside the 2.5 calls the published package still runs.

### Locks — ✅ storage and wait slice

The released `__beaver_lock_waiters__` table, `idx_lock_expires` and
`idx_lock_waiter_id` live in `lock_schema.rs`; `lock.rs` implements the four
2.5 operations over the shared `Owner` operation path. `Database::lock` and
`Database::lock_with` plus `Session::lock` and `Session::lock_with` mirror the
2.5 factory and its defaults (no timeout, 60-second TTL, 100 ms poll).

Each poll is its own short write transaction, so a waiting acquire never holds
a SQLite transaction across an `await`. Rows are ordered by `rowid`, expiry
deletes `expires_at < now` rows before the front is read, `renew` and `release`
match the caller's `waiter_id` only, and `timeout=0` still probes once, as 2.5
did after issue #38. `block=false` removes its own row and returns false. A
blocking wait inside an open transaction is refused after its first poll
instead of holding the writer; a transaction-scoped lock's rows roll back with
it, and `renew` and `release` read the row rather than the acquired flag, so a
release that rolled back leaves its row releasable and renewable by the same
owner. Cancelling a Python wait drops the Rust future and its guard removes
the row; the native guard does the same. A crashed holder's row expires after
its TTL.

One `Lock` is one logical owner, identified by its `waiter_id`. Cloning shares
that owner, as cloning a 2.5 manager does, so two Rust tasks that should contend
create one handle each; the Python `AsyncBeaverLock` keeps one native handle per
task behind the object, so two tasks sharing the Python object are two owners.
The public `Lock::in_session` and `Lock::in_database` re-scope a handle without
losing its row. A nested scope in the same task is the root SQLite transaction,
not a second writer, so a session of any scope in this open database is
accepted; a second `open` of the same file owns another connection and is
refused, as is a re-scope while an operation is in flight, so the scope a wait
started with cannot move under it. A nonowner's probe, renewal and release
match no row and leave the owner's row alone. A task that exits while holding
leaves its lease to the TTL, and the per-task binding is dropped when the task
ends.

That refusal is a deliberate difference from 2.5, not parity. 2.5 lets a
nested child wait on a name its own root transaction holds and blocks forever,
because that transaction owns the writer and can never commit to free the row.
Reproduced on the 2.5.0 wheel: an outer `db.transaction()`, a nested
`db.transaction()`, a child `acquire()` with the default no timeout never
returns; the same script on this port raises `ValueError` after the first poll.
Recognizing the same transaction's own holder, and defining what a nested
shared-transaction wait should do, is a pending shared-transaction follow-up;
this slice makes no async parity claim for that case.

The 2.5 exchange test alternates holders on one live file in both directions,
reaps an expired 2.5 holder and a Rust-crashed holder, checks the unrelated
dict/list/log rows and finishes with `PRAGMA integrity_check = ok`. Four
independent processes with five rounds each keep an in-lock marker exclusive
and the shared counter exact; a crashed process and a cancelled waiter leave no
blocking row. Measured with the 2.5.0 wheel and the 3.0 release wheel in
`benchmarks/results/lock-python-2026-12-01.jsonl` and the engine baseline in
`benchmarks/results/lock-2026-12-01.jsonl`.

### Graph — ✅ storage slice

One released `__beaver_edges__` table and its `idx_edges_target` index, in
`graph_schema.rs` and `graph.rs`, with all nine 2.5 operations over the shared
`Owner` operation path. `link` replaces the same `(collection, source, target,
label)` key; different labels between one pair stay separate edges, and
children, parents and edges keep the primary-key order the 2.5 covering scan
returned. Metadata remains raw JSON text in the row; the Python adapter parses
it and returns `metadata=None` for a NULL row, which is the one deliberate
change from 2.5's accidental `TypeError` on `get` without a model and `ValidationError` with one; 3.0 returns the `None` it stored.

The Python wheel exposes `db.graph()` and `db.graphs()`, and
`Session::graph`/`Tx.graph` join a transaction. A 2.5 → Rust → 2.5 → Rust
exchange test proves the unrelated dict, list and log rows are **row-identical**
before and after each handover; it does not claim the file is byte-identical,
because SQLite may relocate pages while the rows stay the same. It also writes
the parents `z`, `a`, `m` out of order and asserts the exact primary-key order
`a`, `m`, `z`. The browser, CLI, server and remote adapters are the next phase.

Native benchmark on one host (`examples/graph_bench.rs`, raw run in
`benchmarks/results/graph-2026-11-30.jsonl`, every line labelled
`engine=native, profile=release`): 161 µs per single-commit link, 94 µs per
link inside one transaction, and 95–114 µs p50 for children, parents, edges and
get over 2,000 edges. The installed-wheel comparison is
`benchmarks/graph_python.py` (raw run in
`benchmarks/results/graph-python-2026-11-30.jsonl`, ratio is 3.0 ÷ 2.5):
link 0.19×, children 1.09×, parents 0.56×, edges 1.02× and get 1.47×. The
review's 1.6–2.4× read slowdown came from a debug wheel; the release wheel is
the artifact under test. `get` is the one remaining read above 2.5: the engine
call is 95 µs, and the residual is the shared pyo3/tokio bridge plus a
non-covering metadata lookup. Closing it needs a shared read-path change, which
is outside this graph slice.

### Channels — ✅ storage and local delivery slice

The released `__beaver_pubsub_log__` table, its primary key and
`idx_pubsub_channel_timestamp` live in `channel_schema.rs`; `channel.rs`
implements `publish`, `listen`, `history`, `clear` and `count` over the shared
`Owner` operation path. `Database::channel` and `Session::channel` mirror the
2.5 factory, and the wheel adds `db.channel()` with the 2.5 signature and
typed models. Delivery is local-only by decision C2: there is no browser,
server, CLI or remote binding.

One hub per open database keeps the 2.5 `PubSubEngine` contract without a
background task. A subscription records its registration instant; a
demand-driven pump reads rows after the high-water timestamp and dispatches
each row to every subscription that predates it, then the waiter pops its own
copy. An idle waiter sleeps one 100 ms poll interval and a same-process
publish wakes it. The wake records a generation before the read, so a publish
that lands while the read is in flight is not lost between the final pop and
the sleep. The queue is unbounded, as the released `asyncio.Queue` was: a slow
consumer grows memory and never blocks a publisher.

`publish` reads its timestamp inside the write operation, after the writer
lock. Reading it before `BEGIN IMMEDIATE` let a third connection commit a later
row first; a listener advanced its cursor to that row, then the first publisher
committed an earlier timestamp and the cursor skipped it. The regression keeps
the transaction row uncommitted while a third writer commits, proves the
listener sees the third row first, and then proves it sees the transaction row
once on commit; the previous wheel timed out on the second delivery. A first
subscriber on an idle hub also starts at its own registration instant instead
of rescanning the idle backlog: 50,000 rows took **0.149 s** on the previous
wheel and **0.0023 s** on this one (median of five; `benchmarks/channel_rescan.py`).
A subscription retries `LockTimeout`, so another task holding the handle past
`connection_timeout` does not end the stream; a SQL or schema failure still
propagates. `AsyncBeaverDB.close()` closes live subscriptions: a blocked
`next` wakes, the generator's `finally` unregisters it, and a message buffered
before the close is not delivered.

Measured on installed 2.5.0 and the 3.0 release wheel, 10,000 publishes and a
1,000-message live stream on one file, same host, SQLite 3.45.1
(`benchmarks/results/channel-python-2026-12-01-fix.jsonl`): 2.5 **295/s**
(p50 3.12 ms) against the wheel **1,569/s** (p50 0.57 ms), and live **289/s**
against **1,480/s**. `history(100)` is 2.53 ms against 1.80 ms and `count`
1.40 ms against 1.59 ms. The native release engine does **5,532/s**
(p50 0.13 ms) and a 1,000-message stream at 5,569/s
(`channel-2026-12-01-fix.jsonl`), at the same workload sizes as the wheels.
Artifact hashes are in the raw JSONL lines: 2.5
`cd4408be1866bb33f3bbbe3450a16c07128fda4f5b606fba069219adfa0478d3`,
3.0 `bc1e24fbc2d708c3549979fc3a9c37b450e94e76961c486f15f011a00dc20934`.

Tests: the Rust integration suite covers multi-subscriber fan-out, empty and
late subscription, ordering, a dropped wait, transaction commit and rollback,
refusal to listen inside a transaction, two handles, a third writer against
both a blocked publish and an open transaction, recoverable connection
contention and a permanent read failure. The two-process test publishes and
listens in both directions. The installed 2.5 exchange alternates 2.5 and Rust
over one file, proves live delivery both ways, byte-compares the unrelated
dict/list/log rows and compares the schemas. The wheel suite adds typed models,
cancellation cleanup, the factory and database-close wake/cleanup/no-delivery.
A differential test runs the same scenarios against both public boundaries and
compares the results. The channel modules are in the shared-core coverage gate
at the pin above.

Known limits: delivery is local and no network replay is promised. A row
stamped earlier than a listener's cursor by a 2.5 or external writer, or by a
backward wall-clock jump, can be missed; the 3.0 writer lock prevents the
concurrent-commit case that this slice fixes, not arbitrary clock skew. The
late-registration differential covers only a row the 2.5 poller had already
passed through a sentinel on another channel; it does not claim a general
replay boundary. Cross-process delivery has the 100 ms poll as its latency
bound; same-process delivery is woken without that timer, subject to normal
task scheduling.

### Events — ✅ storage, dispatch and automatic mutation events

The released `__events_<topic>__` channel carries the 2.5 envelope
`{id, event, payload, timestamp}`. `events.rs` maps a topic to that channel,
validates the envelope on emit and parses it on delivery; `Database::events`
and `Session::events` are the factory and its transaction scope. There is no new
table: the bus is the channel slice's `__beaver_pubsub_log__` row and its hub.
The Rust bus has the full callback lifecycle: `attach` returns an `EventHandler`
whose `off` is idempotent, `attach_async` registers a future-returning callback
that dispatch awaits in registration order (so the body may write, emit or
detach itself), `dispatch` is a driver future that snapshots the callbacks
(self-detach is safe), `emit` builds the released envelope with its `id` and
`timestamp`, `emit_raw` keeps a 2.5 producer's text, and `close` refuses later
`emit`/`attach` with `Error::BusClosed` without writing a row.
A cancelled driver closes the bus; a second driver is refused. Two
`db.events(topic)` handles share one registry; the low-level `EventStream`
(`subscribe`/`next`/`close`) stays available for a host with its own
dispatcher. The manager portal `events`/`on`/`off` exists on every ported
manager with the 2.5 topic `<kind>:<name>`.

Three decisions differ from 2.5 on purpose. Delivery is **committed-only**: the
bus reads through the normal connection lock, so a listener never sees an
uncommitted event and a rollback publishes nothing; 2.5's poller shared the
writer's connection and could leak the row. `attach` **returns after the
subscription is registered**, so an emit after `await attach(...)` is
deliverable without the 100 ms sleep that made `test_events_detach` racy; that
test now waits on the subscription and on a sentinel event instead. Callback
failure is **isolated**: a raising sync or async callback, a panic while
building or polling an async callback's future, a malformed envelope
or a payload that fails the typed model is reported through the event loop and
skipped, while 2.5 killed the dispatch task on the first such failure.

A manager's bus is **untyped on purpose**: it carries the automatic mutation
payloads (`{"key": key}`, `{"index": index}`), which are metadata, not the
manager's value model. Validating them against `_model` is what killed a typed
manager's listener on 2.5 and in the first 3.0 wheel; a typed payload belongs on
`db.events(name, model=User)`. Closing a wheel bus is enforced too: `emit`
raises before it touches the connection, so no row is written after `close()`.

Delivery is live and local-only: an event emitted before `attach` is history,
not delivery, and the registration boundary inherits the #83 wall-clock limits
(an external writer's clock counts, and a backward step can miss or replay).
The queue is unbounded, as the released `asyncio.Queue` was. Closing the
database cancels each bus, closes its subscription and leaves no pending task.

Automatic mutation events (`@emits` in 2.5) are in the shared core too. The
manager mutates and appends its envelope in the same transaction, so commit
publishes both and rollback publishes neither; no callback runs under the
write lock. The released names, payloads, order and duplicates are reproduced,
including `blob.set`'s `put` then `set` and `list.insert`'s `prepend`/`push`
plus `insert`. Emission is gated on the manager's bus having been opened in
the writing process, as 2.5's `_event_manager is not None` was: no bus means
no row, and another process's listener sees the row only when the writer
opened its bus. The six atomic `load()` imports publish the 2.5 per-item
events in the same transaction: `clear` then the item events for dict, list,
log and blob, item events only for queue and docs, and nothing for a rejected
import or a rollback. `vectors.delete` of a missing id succeeds and publishes
`delete {"id": ...}`, as 2.5 did. The full 72-case matrix matches installed
2.5.0 exactly; [issue 86](issues/86-automatic-mutation-events-in-the-3-0-core.md)
records the matrix, decisions and limits.

### Vectors — ✅ on `main`

Four tables in the same file: the released `__beaver_vectors__` rows, a
configuration row, the graph nodes and the measured recall curve. Exact while
the values fit `exact_bytes` (48 MiB by default), the graph above it, a
`recall` target only after `calibrate`. Python and the browser share the
options and the errors, and a collection joins a transaction. The browser
binding is `db.vectors()` and `tx.vectors()` in `web/beaver.js` over
`WebVectors` in `src/web.rs`; `tests/vectors_browser.py` checks 24 assertions
in Chromium and `tests/batched_browser.py` checks the batch callbacks for
blobs, docs and sketches. [`VECTORS-GUIDE.html`](spike/dict/VECTORS-GUIDE.html)
documents both bindings; the coverage gate includes `vectors.rs`,
`vectors_schema.rs` and `vector_graph.rs`.

## Engine — Phase 1 of design doc

| Feature | Status | Notes |
|---|---|---|
| Async-first core (`AsyncBeaverDB`) | ✅ | `core.py` owns the single `aiosqlite` connection + transaction reentrancy |
| Sync facade (`BeaverDB`) | ✅ | Reactor Thread + `BeaverBridge` (Portal Pattern) |
| All `IBeaver*` protocols | ✅ | `interfaces.py` (619 LOC) defines the SID surface |
| Pub/Sub on asyncio primitives | ✅ | `channels.py` |
| Locks via async polling | ✅ | `locks.py` |

## High-perf features — Phase 2

| Feature | Issue | Status | Notes |
|---|---|---|---|
| LSH hybrid vector search | #24 | ⚠️ wired, low recall on small/uniform data | Schema in core.py, `_ensure_lsh_hyperplanes` + `near(method="lsh")` work. **Smoke (2k random unit vectors, k=10): exact=10 results 13.7ms; lsh=1 result 3.8ms; overlap=1/10.** Worth tuning before 2.0; may be expected on small N below the documented 10k crossover. |
| `.batched()` API | #27 | ✅ on 6/7 managers | dict, list, log, blob, docs, sketch. Queues excluded per #27 §5 (batch consumption is `acquire()`'s job). Each batch buffers writes and flushes via one `executemany` per table inside one transaction. |
| Probabilistic sketches | #30 | ✅ in 2.5, reworked in the 3.0 core | 2.5: `ApproximateSet` (HLL + Bloom packed), one `error_rate`, one blob rewrite per add. 3.0: the Rust core, two dials, a flush window, a revision and `merge` — see "The 3.0 core" above. |

## Stability + client parity — Phase 3

| Feature | Issue | Status | Notes |
|---|---|---|---|
| `.dump()` coverage | #18 | ✅ on six primary managers | dict, list, queue, blob, log, docs. vectors/channels/sketches/graphs/events out of scope for 2.0. |
| `.load()` coverage | #18 | ✅ JSON on six primary managers | dict, list, queue, blob, log, docs. Symmetric to `.dump()`. Strategies: `overwrite` (default, clears first) / `append`. Blob requires `payload=True` dumps. |
| JSONL streaming dump+load | #18 | ✅ on six primary managers | Both directions stream; dump via async generator, load line-by-line. Blob JSONL always carries the payload. Smoke: 1k log entries round-trip. |
| YAML dump+load | #18 | ⏸ deferred to 2.1 | JSON + JSONL satisfy the ETL story; YAML is a human-readable nicety, parked unless requested. |
| HNSW vector strategy | #28 | ⏸ deferred indefinitely | Numpy-only constraint: no `hnswlib` / `faiss` / compiled-wheel deps. Unfreezes only if/when we design a pure-numpy ANN beating LSH on >100k. Linear + LSH are the only vector strategies 2.0 ships. |
| SID consumers (CLI / Server / Client) | #36 | ✅ slice 4 (dict + list + queue + log + sketch) | Slice 1: 8 dict methods. Slice 2: generalized `_router_for_manager` with path-param coercion (`int`, `float`, `Union[int, slice]`); NamedTuple results serialized as dicts; 11 list + 5 queue methods. Slice 3: 4 log methods (log/range/count/clear), recursive NamedTuple serialization for `range()` returning `list[LogEntry]`. Slice 4: 4 sketch methods (add/contains/count/clear); `capacity` and `error_rate` travel as factory query parameters. The manager cache now keys on the factory arguments (#43), so the server no longer needs a fresh manager per request. Dict secrets travel in an `X-Beaver-Secret` header and logs accept `indexed`, and remote `queue.get()`/`log.range()` rebuild `QueueItem`/`LogEntry` (#50). Round-trip end-to-end via CLI `beaver {dict,list,queue,log,sketch} ...`. Remaining managers: blob, docs, vectors, channels, graphs, events. |
| CLI admin commands | #15 | ❌ none | Layered on top of #36. Phase 2 work. |
| Concurrency tests | #19 Phase 3 | ✅ | `tests/concurrency/` covers cross-process lock mutual exclusion, list-push contention, log reader/writer race, and `.batched()` transactional isolation. 4 tests, ~16s wall-clock. `make test-concurrency` runs the suite. |
| API/CLI tests | #19 Phase 4 | ❌ none | Blocked on #36. Phase 2 work. |

## Test suite

| Metric | Value |
|---|---|
| Unit tests | 376 passing |
| Integration tests | 2 passing (`test_sync.py`, `test_server_subprocess.py`) |
| Concurrency tests | 4 passing (`tests/concurrency/`) |
| Total coverage | 88% |
| Wall-clock (`make ci`) | ~26s after deps cached |
| Wall-clock (`make test-all`) | ~44s |
| Known warning | 1 — unraisable exception (event loop closed) in pubsub teardown; cosmetic |

## Build + ops

| Item | Status |
|---|---|
| `make ci` (format-check + unit tests) | ✅ green |
| `make test-all` (format-check + unit + integration + concurrency) | ✅ green |
| `make test-concurrency` (concurrency only) | ✅ green (~16s) |
| `make sync` | ✅ |
| `pytest-timeout` (default 30s/test) | ✅ |
| GitHub Actions CI on push/PR | ✅ |
| `pyproject.toml` `beaver` script entry | dropped in Phase 0 (re-added in Phase 2 with #36) |
| Optional extras `[security]`, `[remote]` | declared, install OK |
| `[hnsw]` extra | not yet declared |
| `[yaml]` extra | not yet declared |

## README + docs honesty

| Doc | Honest? | Notes |
|---|---|---|
| `README.md` | ✅ | Points to the guide's chapters; no walkthrough of its own |
| `docs/chapters/` | ✅ executable | scriptorium guide; every block runs at render, gated by `make docs-check` (#44) |
