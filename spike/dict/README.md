# Async transactional dictionaries, lists, queues, time logs, channels and events

This directory builds the 3.0 release candidate under the production identities
in [PACKAGING.md](PACKAGING.md): crate `beaver-db` with lib `beaver_db`, wheel
distribution `beaver-db`, import `beaver`, and npm package `beaver-db`. The
published 2.5 release is still built from the repository root; the candidate
does not change those jobs.

One Rust crate owns SQLite operations, key identity, JSON values, TTL, batch
savepoints, time-ordered logs, channels, events and transaction leases. Native calls use Tokio's blocking pool for
SQLite. PyO3 bridges Rust futures to asyncio. The browser compiles rusqlite
and SQLite into WASM and runs the module in a dedicated worker. An OPFS
sync-access-handle pool persists the database across worker lifetimes.

## Python

```python
from beaver import AsyncBeaverDB

async def example(path):
    async with AsyncBeaverDB(path) as db:
        prefs = db.dict("prefs")
        async with db.transaction():
            await prefs.set("theme", "dark")
            assert await prefs.get("theme") == "dark"
```

## Rust

```rust
let db = beaver_db::Database::open(path).await?;
let tx = db.transaction().await?;
tx.dict("prefs").set("theme", serde_json::json!("dark"), None).await?;
tx.finish(true).await?;
```

Dropping the last unfinished transaction handle rolls it back. Operations on
the database wait for an active transaction to finish. Use the transaction
handle for calls inside its scope.

## Remote client

The async HTTP(S) client is an optional feature. It builds on native targets
only; the default local crate, the Python extension and the WASM build keep
their existing dependency sets.

```bash
cargo add beaver-db --features remote
cargo run --example remote_client --features remote
```

The example reads `BEAVER_URL` and, when set, `BEAVER_API_KEY`. This is the
public surface it compiles against:

```rust
use beaver_db::{Client, Error};
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::with_api_key("http://127.0.0.1:8000", "change-me")?;
    let settings = client.dict("settings");
    settings.set("theme", json!("dark"), None).await?;
    assert_eq!(settings.get("theme").await?, json!("dark"));

    if let Err(Error::Remote { status, error, message, .. }) =
        settings.get("missing").await
    {
        eprintln!("server refused the read: {status} {error}: {message}");
    }
    Ok(())
}
```

Every call returns `beaver_db::Result<T>` (the crate's `Result` with
`beaver_db::Error`). The variants a remote caller should handle are:

- `Error::Remote { status, error, message, detail }` for the reviewed
  `{error, message, detail}` envelope. `error` is the server's class name,
  such as `AuthError`, `KeyError`, `BeaverReadOnlyError` or `ValueError`.
- `Error::Http` when no response arrived: DNS, connect, TLS, read or body
  failure. Dropping the future cancels before an error is produced.
- `Error::LocalOnly` before any request for a C2 or file-level operation that
  has no wire route.
- `Error::Invalid` for client-side validation of names, indexes, base64 bytes
  or option combinations that run before a request.

Cancellation is dropping the request future; there is no token and no cancel
method. A `Client` clones cheaply and shares one connection pool, so the same
client remains usable after a canceled call:

```rust
let queue = client.queue("jobs")?;
let mut pending = Box::pin(queue.get(true, None));
tokio::select! {
    item = &mut pending => { item?; }
    _ = stop.await => {}
}
drop(pending); // cancels the outstanding request
let _ = client.dict("settings").count().await?;
```

The builder's default total timeout is 30 seconds. Use
`Client::builder(url).no_timeout().build()?` when a blocking queue `get` has no
deadline of its own. Bearer auth is
`Client::with_api_key(url, key)`; a dictionary secret goes through
`Client::encrypted_dict(name, secret)` in `X-Beaver-Secret` and never in a URL.

| Family | Wire operations |
|---|---|
| dict | 8 |
| list | 11 |
| queue | 5 |
| log | 5 |
| sketch | 4 |
| blob | 10 |
| documents | 7 (plus the `query()` builder over `search`) |
| vectors | 6 |
| total | 56 |

Actual limits: there is no graph, channel, lock or event support. Those 21 C2
operations are public proxies that return `Error::LocalOnly` without a request
or a local engine. `dict.keys/values/items`, every family's `dump`/`load` and
`log.live/explain/reindex` are local-only for the same reason. The client never
opens SQLite, never falls back to a local database, has no streaming or
chunked transfer, and does not build for WASM.
The server surface is the reviewed 3.0 collection wire, not raw SQL or the
C14 file operations.

## Read-only opens

```rust
let db = beaver_db::Database::open_read_only(path).await?;
assert_eq!(db.dict("prefs").get("theme").await?, serde_json::json!("dark"));
assert!(db.dict("prefs").set("theme", serde_json::json!("light"), None).await.is_err());
```

```python
async with AsyncBeaverDB(path, read_only=True) as db:
    assert db.read_only
    assert await db.dict("prefs").get("theme") == "dark"
```

`open_read_only` (Rust) and `read_only=True` (Python) open an existing file
through SQLite's ordinary read-only connection: shared read locks, the
committed WAL and a stable snapshot inside a read transaction. A writer that is
already open, or one that starts after the open, is safe; a hot WAL, a
`FULL`/`TRUNCATE` checkpoint and a zero/header-only WAL all read normally.
SQLite may create or map `-shm` (its coordination sidecar); the database and
`-wal` are never written. No table is created and no `user_version` is stamped,
so a 0444 file in a 0555 directory opens through the explicit sealed mode. The
property is `Database::read_only()` and `AsyncBeaverDB.read_only`. Every write raises
`Error::ReadOnly` in Rust and `BeaverReadOnlyError` in Python before SQLite runs
it, including transactions, locks, events written by a mutation, sketch buffers
and imports.

`open_sealed_read_only` / `sealed=True` is the explicit contract for a source
with no writer now or ever; only that mode opens `immutable=1`. The default
never infers it from permissions, sidecar size, or a failed lock, and a busy,
recovering or permission-denied source fails with `ReadOnlyUnavailable` or
`HotJournal`. SQLite's extended code decides which: only
`SQLITE_READONLY_ROLLBACK` is a hot journal, so an empty or stale journal stays
`ReadOnlyUnavailable`.

A partial, historical, foreign or 1.x schema raises the incompatible-schema
error and is left byte-identical. A complete 2.5 archive is copied with
`VACUUM INTO` into a private snapshot, upgraded there, and read without
modifying the source, including archived sketches. See the
[read-only guide](READ-ONLY-GUIDE.html) and
[validation](READ-ONLY-VALIDATION.html). The browser has no read-only open in
this slice.

## Raw application SQL

Raw SQL is a view over the one engine connection, not a second handle. It is
for the application's own tables in the same `.db` as beaver's managers.

```rust
let db = beaver_db::Database::open(path).await?;
db.sql_execute(
    "CREATE TABLE app(id INTEGER PRIMARY KEY, label TEXT, data BLOB)",
    beaver_db::SqlArguments::default(),
).await?;
db.sql_execute(
    "INSERT INTO app(label, data) VALUES (?1, ?2)",
    beaver_db::SqlArguments::positional(vec![
        beaver_db::SqlParam::Text("one".into()),
        beaver_db::SqlParam::Blob(vec![0, 1, 2]),
    ]),
).await?;
let rows = db
    .sql_execute("SELECT label, data FROM app", beaver_db::SqlArguments::default())
    .await?;
```

Python exposes the same surface through `db.connection` and every manager's
`connection`:

```python
async with AsyncBeaverDB(path) as db:
    conn = db.connection
    await conn.executescript("CREATE TABLE app(id INTEGER PRIMARY KEY, data BLOB)")
    await conn.execute("INSERT INTO app(data) VALUES (?)", (b"\x00\x01",))
    cursor = await conn.execute("SELECT id, data FROM app")
    row = await cursor.fetchone()
    assert row["data"] == b"\x00\x01"
```

`sql_execute`, `sql_executemany` and `sql_executescript` on `Database` and
`Session` take the same connection lease as every manager. Inside
`db.transaction()` they join that session; an exception or cancellation rolls
it back and a script does not issue an implicit `COMMIT`. Outside a
transaction, each statement keeps SQLite's autocommit behaviour. Parameters and
rows cover `None`, integers, reals, text and blobs; Python accepts positional
sequences or named mappings.

The bounded surface denies transaction control, savepoints, `ATTACH`/`DETACH`,
pragmas with a value and writes or DDL that name a `__beaver_*` table. It is
local only: no `@expose` route, server endpoint or remote client method carries
it. A read-only or sealed open keeps SQLite's read-only enforcement and raises
`Error::ReadOnly` / `BeaverReadOnlyError`. Closing the Python connection view
retires the view, not the database; after `db.close()` outstanding views and
cursors raise `SessionClosedError`.

## JavaScript

```javascript
import {AsyncBeaverDB} from "./web/beaver.js";

const db = await new AsyncBeaverDB("/example.db").connect();
await db.transaction(async tx => {
    await tx.dict("prefs").set("theme", "dark");
});
await db.close();
```

Import the module from a dedicated worker on a secure origin or localhost.
Use the callback's scoped handle for every operation inside the transaction.
An operation on the outer handle queues behind the transaction. Python
identifies the owning asyncio task and keeps the existing context-manager syntax.

## Reproduce

Run in this directory. The native Linux build requires a C compiler and the host SQLite shared library. See the [Python build prerequisites](README-PYTHON.md) for the linker setup. The WASM build
also requires a Clang installation with the wasm32 backend. Match the
wasm-bindgen CLI to Cargo.lock. The browser test starts its own local HTTP server.

```bash
cargo test --locked
python3.12 -m venv .venv
. .venv/bin/activate
pip install 'maturin>=1.8,<2' playwright pytest pytest-asyncio
maturin build --locked -i python
pip install target/wheels/*.whl
python tests/python_contract.py
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130 --locked
CC_wasm32_unknown_unknown=clang cargo build --locked --target wasm32-unknown-unknown
wasm-bindgen --target web --out-dir web/pkg target/wasm32-unknown-unknown/debug/beaver_db.wasm
playwright install chromium
python tests/browser.py
python tests/browser_exchange.py
python tests/sketch_browser.py
python tests/vectors_browser.py
python tests/batched_browser.py
python -m pytest -q -o asyncio_mode=auto tests/test_python_lock.py
```

Set CHROMIUM to use an existing Chromium executable. To compare against the
released Python interface, install beaver-db==2.5.0 in a separate environment.
Run the following with REFERENCE_PYTHON set to that environment's interpreter.

```bash
BEAVER_REFERENCE=1 "$REFERENCE_PYTHON" tests/python_contract.py
python tests/exchange.py "$REFERENCE_PYTHON"
REFERENCE_PYTHON="$REFERENCE_PYTHON" cargo test --locked --test lock -- --ignored
```

## Time log

`Database::log(name)` and `indexed_log(name, fields)` append timestamped JSON
entries, query an inclusive range with dotted-field filters, maintain the
released `__beaver_field_index__` side tables, and expose a cancellable
timestamp-cursor live stream. The [log binding contract](LOG-BINDING-CONTRACT.html)
defines value, error, raw codec and feature mappings for the Python and
JavaScript adapters.

```rust
let log = db.indexed_log("audit", vec!["actor".into()])?;
log.append_at(serde_json::json!({"actor": "reader"}), Some(1.0)).await?;
let page = log.range(beaver_db::LogRange::new().limit(10)).await?;
```

The log slice has no gate of its own: the shared-core gate covers its modules
inside the 7,705-line pin. To measure the three sources alone, run the native
lane by hand as [LOG-VALIDATION.html](LOG-VALIDATION.html) documents:

```bash
# instrumented `cargo test --test log --test log_process -- --include-ignored`,
# then llvm-cov export over src/log.rs src/field_index.rs src/log_schema.rs
```

## Binary blobs

`Database::blob(name)` stores bytes under string keys with optional JSON
metadata in the released `__beaver_blobs__` table. The [blob binding
contract](BLOB-BINDING-CONTRACT.html) fixes the key rules, the error mapping,
the row order and both interchange formats. The Python and browser guides show
the client API.

```rust
let files = db.blob("files")?;
files.put_raw("a".into(), vec![0, 255], Some(r#"{"kind":"raw"}"#.into())).await?;
assert_eq!(files.get("a").await?, vec![0, 255]);
let json = files.dump(beaver_db::Format::Json, true, Vec::new()).await?;
```

Blobs have no TTL and no encryption in 2.5, and this slice adds neither. A
payload is materialized in memory on every path, so measure a representative
size before relying on this for large files. The browser always commits with
FULL because OPFS uses a rollback journal, as the JavaScript guide explains.

## Documents with full text and fuzzy search

`Database::docs(name)` stores JSON documents under string ids in the released
`__beaver_documents__` table and maintains its FTS5 index and trigram side table.
The [document binding contract](DOCS-BINDING-CONTRACT.html) fixes the flattening
rules, the query SQL, the error mapping and both interchange formats. The
[Python](DOCS-PYTHON-GUIDE.html) and [browser](DOCS-JS-GUIDE.html) guides show
the client API.

```rust
let docs = db.docs("notes")?;
docs.index_raw("a".into(), r#"{"title":"alpha beta"}"#.into(), true, true).await?;
let hits = docs.query_raw(beaver_db::DocQuery {
    fts: Some("alpha".into()),
    ..Default::default()
}).await?;
assert_eq!(hits[0].id, "a");
```

Full text uses the porter tokenizer and the released `MIN(f.rank)` scoring;
fuzzy search counts matching trigrams. Filters compile to `json_extract` and are
a full scan, as in 2.5. Load rebuilds the full-text index only, because a dump
carries documents and not their trigrams. The browser compiles FTS5 into its
WASM SQLite, so both indexes work offline.

## Vector collections

`Database::vectors(name)` opens or creates a collection in the released
`__beaver_vectors__` table, with a configuration row, a graph of nodes and a
measured recall curve beside it. Below `exact_bytes` (48 MiB by default) a
search scans; above it the graph answers. The [vector guide](VECTORS-GUIDE.html)
covers the options, both bindings, transactions, the error mapping and the
validation commands.

```rust
let emb = db.vectors_with("emb", beaver_db::VectorOptions {
    dim: Some(4),
    ..Default::default()
})?;
emb.set_with("a", vec![1.0, 0.0, 0.0, 0.0], Some(r#"{"kind":"a"}"#.into())).await?;
let found = emb.near(vec![1.0, 0.0, 0.0, 0.0], beaver_db::Near::k(2)).await?;
assert_eq!(found.hits[0].id, "a");
```

## Sketches

`Database::sketch(name, SketchOptions::default())` stores one 64-byte header and
one fixed-size payload in the same file, with separate membership and count
dials, a flush window and `merge`. The design and its measured numbers are in
[the spec](../../plans/2026-11-30-sketches-design.html); chapter 12 of the
guide documents the 3.0 surface beside the 2.5 calls.

## Graphs

`Database::graph(name)` stores directed edges in the released
`__beaver_edges__` table, keyed by collection, source, target and label.
Linking the same key replaces the row; a second label between the same pair is
a separate edge. Traversal is explicit about order, and metadata stays raw JSON
text in the row, so the host parses it.

```rust
let social = db.graph("social")?;
social.link("alice".into(), "bob".into(), "follows".into(), Some(r#"{"since":2020}"#.into())).await?;
assert_eq!(social.children("alice", None).await?, ["bob"]);
let edge = social.get("alice", "bob", "follows").await?;
assert_eq!(edge.metadata.as_deref(), Some(r#"{"since":2020}"#));
```

The Python wheel exposes `db.graph()` and `db.graphs()`. `tests/graph.rs`
alternates installed 2.5 and the Rust engine over one file and checks the
unrelated dict, list and log rows. The browser, CLI, server and remote adapters
are the next phase.

## Locks

`Database::lock(name)` and `Session::lock(name)` keep the released
`__beaver_lock_waiters__` rows and indexes. The four operations are `acquire`,
`renew`, `release` and `clear`; `LockOptions` carries the 2.5 defaults (no
timeout, a 60-second TTL and a 100 ms poll). Waiters are ordered by `rowid`,
expired rows are deleted before the front is read, and every poll is its own
short write transaction, so an async wait never holds a SQLite transaction.
`renew` and `release` touch only the caller's `waiter_id`; `clear` deletes the
whole name. A blocking wait inside an open transaction is refused after its
first poll, and a transaction-scoped lock's rows roll back with it.

One `Lock` is one logical owner. Cloning shares it, so two Rust tasks that
should contend create one handle each; the Python `AsyncBeaverLock` keeps one
native handle per task, so two tasks sharing the Python object are two owners.
`Lock::in_session` and `Lock::in_database` are public and keep the waiter id.
A nested scope in the same task is the root SQLite transaction, not a second
writer, so a session of any scope in this open database is accepted; a second
`open` of the same file owns another connection and is refused, as is a
re-scope while an operation is in flight. A nonowner's `renew` or `release`
matches no row.

Beaver 2.5 let a nested child wait, with the default no timeout, on a name its
own root transaction held and blocked until cancelled, because that transaction
could never commit to free the row. 3.0 refuses the wait; matching the same
transaction's own holder is a pending shared-transaction follow-up.

```rust
let lock = db.lock("registry")?;
assert!(lock.acquire(false).await?);
assert!(lock.renew(Some(std::time::Duration::from_secs(30))).await?);
lock.release().await?;
```

The [lock exchange test](tests/lock_exchange_25.py) alternates installed 2.5
and this engine as holders on one file, reaps a crashed 2.5 holder and a
Rust-crashed holder, and checks the unrelated tables and SQLite integrity.
`tests/lock_process.rs` runs four independent processes, an expired holder and
a cancelled waiter. The browser binding and the CLI/server/remote adapters are
the next phase.

## Events

`Database::events(topic)` and `Session::events(topic)` publish and subscribe on
the released `__events_<topic>__` channel. The bus keeps the 2.5 envelope text
`{"id", "event", "payload", "timestamp"}` and one committed
`__beaver_pubsub_log__` row per event. `events(topic)` on one database caches
one bus, so two handles for one topic share one callback registry.

```rust
let bus = db.events("tickets")?;
let handler = bus.attach("closed", |record| {
    println!("{} {}", record.id, record.payload["ticket"]);
    Ok(())
}).await?;
let driver = tokio::spawn(bus.dispatch());

// The typed path builds the released envelope and returns it with its id and
// envelope timestamp; `emit_raw` keeps a 2.5 producer's text byte for byte.
let record = bus.emit("closed", &json!({"ticket": "T-1"})).await?;
assert_eq!(record.payload["ticket"], "T-1");

handler.off();          // idempotent; safe from inside a callback
bus.close();            // refuses later emit/attach and writes nothing
driver.await??;
```

`attach_async` registers a future-returning callback for an async consumer;
dispatch awaits it in place, in registration order, so it may write, emit or
detach itself like a synchronous one. A host that wants concurrent callbacks
spawns a task from a synchronous callback instead.

`EventStream` stays the low-level layer: `subscribe` registers a live stream
and `next` yields `EventRecord`s to a host that owns its own dispatcher.
`attach` returns after the subscription is registered, so a later `emit` is
preserved even if the driver starts later. `dispatch` snapshots the callbacks
(a handler may detach itself), reports and skips a callback error or panic
through an optional failure handler, and refuses a second driver. A panic is
caught at the callback boundary only on unwind-capable targets; a
`panic = "abort"` target such as the WASM probe aborts first, as it does for
any panic. Dropping or
cancelling the driver closes the bus instead of leaving a subscription
queueing rows. A transaction handle joins the caller's transaction for `emit`
and refuses to start a subscription while it is open; delivery is
committed-only. `EventRecord` fills a missing envelope `id`/`timestamp` the way
the released pydantic reader does and rejects a present value of the wrong
type.

The Python wheel adds `Event`, `EventHandler`, `db.events(name, model=None)` and
the manager portal `events`/`on`/`off`; a manager's topic is `<kind>:<name>`.
`attach` returns after the subscription is registered, so an emit after
`await attach(...)` needs no sleep. A raising callback, a malformed envelope or
a payload that fails the typed model is reported through the event loop and
skipped; the bus keeps running. That is a deliberate change from 2.5, which
killed the dispatch task on the first sync callback or validation error.
Closing a bus is enforced: `emit` raises `SessionClosedError` before it touches
the connection and no row is written. A manager's bus is **untyped on
purpose**: it carries the automatic mutation payloads (`{"key": key}`,
`{"index": index}`), which are metadata, not the manager's value model.
Validating them against `_model` killed a typed manager's listener on 2.5; a
typed payload belongs on `db.events(name, model=User)` instead.
Delivery is committed-only and local-only; an event published before `attach`
is available in history. Live events use the channel's committed publication
sequence, including explicit emits and automatic mutation events. Envelope
and history timestamps stay wall-clock metadata. See the channel section in
[the Python guide](README-PYTHON.md) for SQLite interchange and delete rules.

Automatic mutation events (`@emits` in 2.5) now live in the shared manager
paths. A `manager.set(...)` appends its `set` envelope in the same transaction
as the row, so a commit publishes both and a rollback neither; callbacks run
only after the transaction, never under the write lock. The released names,
payloads, order and duplicates are reproduced, including `blob.set`'s `put`
then `set` and `list.insert`'s composed `prepend`/`push` plus `insert`. The
gate is the manager's bus having been opened in the writing process, as 2.5's
`_event_manager is not None` was: no bus, no row. Batch scopes stay silent. The
full matrix and its one measured difference (`vectors.delete` of a missing id
raises in 3.0) are in
[issue 86](../../issues/86-automatic-mutation-events-in-the-3-0-core.md).

## Dictionary contract and verification

The [Rust contract](BINDING-CONTRACT.md) defines transactions, physical TTL
visibility, encrypted dictionary authentication and the Beaver 2.5 interchange
formats. The [Python guide](README-PYTHON.md) covers Pydantic models, task
ownership and file-like input. The [JavaScript guide](JS-GUIDE.md) covers
callback scopes, worker storage and staged file output.

The migration includes CRUD, paginated iteration, transactional batches, typed
values, encrypted namespaces and atomic JSON/JSONL import. Native tests check
the schema, timeouts, cancellation, recovery and encrypted exchange against
2.5. The same 13 public operation cases run on Rust, both installed Python
implementations and a real browser worker. Additional client tests exercise
runtime-specific lifecycle and error behavior. The browser exchange test
moves JSON and JSONL from Python to Chromium and back and checks the resulting
objects, including literal JSON property names.

Run the opt-in Rust interchange test with a Python environment containing the
published beaver-db[security]==2.5.0. The environment used to test the new
wheel also needs pytest and pytest-asyncio for its Python-specific tests.

```bash
REFERENCE_PYTHON="$REFERENCE_PYTHON" cargo test --locked -- --include-ignored
python -m pytest -q -o asyncio_mode=auto tests/test_python_slice.py tests/test_native_runtime.py
```

The Python package is installed as beaver so both implementations can
be tested independently. The browser uses one OPFS worker per origin and the
JavaScript Number safe-integer range. Browser import and export stage full
payloads in memory. Python typed JSON loads and formatted JSON dumps can
also materialize the whole document. Measure workload capacity separately
before sizing a deployment. Other modalities and the sync facade follow separate migration decisions.

### Durable SQLite maintenance (native)

`Database::backup(destination).await` copies committed state to a new file.
`restore_database(source, destination)` does the same from a SQLite path
without running a Beaver schema upgrade. The native copy reads a pinned
snapshot and can run while other WAL connections commit. The backed-up
database uses DELETE journal mode and needs no source sidecars. It includes
Beaver tables, application tables, indexes, triggers, and security metadata.
Flush pending sketch additions before backing up if they must be included.
An in-memory database can be backed up through its open handle.

`Database::checkpoint(mode).await` returns the SQLite busy flag, log frame
count and checkpointed frame count. Passive mode can leave pending frames
with a clear busy flag. Full, restart and truncate can report busy. Checkpoint
wait uses the configured connection timeout and defaults to five seconds.
A successful truncate checkpoint describes that instant. Keep writers paused
through any filesystem copy, or use the SQLite snapshot.

The target must be a new path in an existing directory, with no SQLite
sidecars at the target. Reserved source sidecar names also apply when the
sidecar is absent. Windows reserves case variants. Backup, restore and migration
sync the staging file and publish without replacing an existing destination.
Unix then syncs the parent directory. `PublishedNotDurable` means the complete
destination is visible and that directory sync failed. Windows uses a
same-volume `MoveFileExW` with `MOVEFILE_WRITE_THROUGH`. Success reports the
file flush and Windows write-through move succeeded. Crash recovery depends on
the filesystem and storage stack. A process killed during staging can leave a
private scratch directory.

Rust's `backup_with` and `restore_database_with` accept a cancellation token.
A 2.5 legacy file opened read-only by 3.0 may use an upgraded private
database. Backup through that handle copies the upgraded view. Use path
restore to preserve the original 2.5 table and payload layout. Enable sealed
mode only when the source is guaranteed to remain writer-free. A journal or
nonempty WAL precludes a sealed copy.

Path-based native opens, restore, and migration planning/copy resolve symlinks
and require a single link before opening an existing source with SQLite.
A writable open accepts a plain SQLite `file:` URI when its pathname can
be checked directly. Use a filesystem path for URIs with percent encoding,
fragments, an authority, or a VFS override. Handle backup checks the SQLite
pathname again before starting its snapshot.
A source with multiple links raises `Error::AmbiguousSource` even when the
named path has no sidecars. A different hard link could own the live WAL or
rollback journal. Use the writer's authoritative pathname and remove extra
links while the database is closed. Keep its database and sidecars together.

The check uses Unix file metadata or the Windows link count. Other native
platforms refuse existing sources when they cannot establish the count. It
assumes a filesystem that reports accurate link counts and a stable namespace.
It cannot detect alternate mount names, a removed alias that left sidecars
behind, or path/link changes concurrent with an open or backup. Coordinate
renames, linking and unlinking with all users of the database. Sealed mode
still requires the caller to guarantee that the source stays writer-free.

### Blocking local Python

The development wheel (`beaver-db`) exposes `beaver.BeaverDB`,
`beaver.BeaverBridge`, and `beaver.connect`. Install the wheel
before running this example:

```python
from beaver import BeaverDB

with BeaverDB("notes.db") as db:
    notes = db.dict("notes")
    with db.transaction():
        notes["first"] = {"text": "Stored by the native engine"}
    print(dict(notes.items()))
```

The facade opens immediately and runs the same native async client on one
private reactor thread per handle. Close the handle explicitly or use
`with`. Managers and iterators belong to the handle and calls after close
raise `SessionClosedError`. Close a partially consumed stream with
`iterator.close()`. Closing the database cancels remaining reactor work and
joins its thread. Asynchronous tasks that cooperate with cancellation can
run cleanup before close returns.

Threads can share a handle. A transaction and its reentrant nested scopes belong
to the thread that entered it. As with 2.5, the outer scope controls
commit or rollback. An exception that leaves the outer scope rolls back
the entire transaction, including nested writes. A caught inner
exception leaves those writes in the outer scope. Use the same thread for the
entire scope, including iterators or SQL cursors opened in it. Other callers
have separate tasks and lock owners and follow native contention and timeout
rules. The reactor retires workers when their caller threads exit. The native
engine closes the abandoned transaction's SQL cursors and rolls back its root
scope, allowing a different caller to transact while the database stays open.
Closing still refuses a transaction held by a live caller.

`BeaverBridge(async_db, running_loop)` keeps the transaction on one task of
that loop until scope exit. Closing the bridge or using `with bridge` retires
callers whose threads exited and waits for the rollback and cursor cleanup of
any scope they abandoned before it closes the database. A scope still held by
a live caller still refuses close. The loop stays owned by the application.

As with 2.5, calls can run on a thread that already has an asyncio loop,
but they block that thread. To keep an application loop responsive, use
`AsyncBeaverDB` or run a whole synchronous unit of work in an executor.
Event callbacks run on the reactor. A blocking call back into the same
handle from one of those callbacks raises `RuntimeError`. Both
`db.events(name).attach(...).off()` and `manager.on(...).off()` are blocking.
`db.events(name).on(event, callback)` and `.off(event, callback)` address the
`events:<name>` topic, as in 2.5. Use `attach` and `detach` for the bus's own
topic. The installed 2.5 bridge exposes generic `(*args, **kwargs)` wrappers
and returns a handler with an async `off()` from `on()`. The native bridge
exposes `(event, callback)` and wraps the handler's `off()` as a blocking call.
Document query builders remain fluent and `execute()` returns their rows
synchronously.

`connect(path)` selects the local blocking facade, and `connect(path,
sync=False)` selects the async client. HTTP(S) sources are rejected.
The package retains its development distribution and import names.
The constructor accepts the released default cache, WAL, temp-memory and
mmap options. Custom values for those four options raise `ValueError`
because the native engine owns those policies. `read_only` uses the native
live-file semantics. For immutable snapshots use `read_only=True,
sealed=True`.

Native manager behavior also applies to the blocking API, including its
error classes, bounded raw-SQL interface and file format restrictions.
Connection and cursor properties use the native SQL implementation. For
example, `connection.row_factory` is inherited by new cursors, and
`cursor.arraysize` controls the default size of `fetchmany()`.

Sketches use native raw or JSON encoding, with JSON selected by default
when a legacy `model` argument is supplied. The installed 2.5.0 probe writes
one archived string, `"old"`. Both native Python clients recover count `1`,
but find the archived member using the bytes `b'"old"'`. Both native encodings
pass strings as UTF-8 bytes, so choosing `encoding="json"` still misses the
archived string. The probe checks live and sealed read-only access and verifies
that the database bytes stay identical. Restoring transparent archived
membership requires a shared encoding decision and fixtures for strings, bytes
and models across fresh and archived collections.

Blocking vector search returns a list of vector
items. It accepts `method="auto"` and `method="exact"` with the collection
metric. Legacy LSH forcing and per-query Python metric callbacks are
unsupported. The native async vector API returns hits and search statistics.
See the contract inventory in `plans/` for the
native migration boundaries.

Run `bash spike/dict/tests/verify_python_sync.sh /tmp/beaver-sync-check` from
the repository root to build the wheel, install it and released 2.5.0 into
separate environments, compare 103 manager operation assertions, run the
existing sync consumer smoke and check reactor behavior. The 103 assertions
cover the inventory's direct manager operations. The review probe separately
measures event routing, signatures and archived membership. The output
directory contains both reports and the verified wheel identity. Constructor
options, vector callback metrics and LSH, and the full released SQL and
manager signatures still need separate parity work.
