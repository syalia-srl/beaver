# Python dictionary client

See the [Python list client guide](LIST-PYTHON-GUIDE.html) for list operations,
transaction semantics, interoperability, and wheel verification. See the
[Python priority queue client guide](QUEUE-PYTHON-GUIDE.html) for queue
operations, codecs, cancellation, and file interchange.

## Remote collection slice

The base wheel remains local-only. Installing the `remote` extra adds
`beaver.server.create_app` and the async/sync clients for 56 operations over 47
paths: the reviewed 2.5 contract of eight dictionary, eleven list, five queue,
five log and four sketch, plus the #75 C14 additions of ten blob, seven
document and six vector routes. Installed `beaver-db==2.5.0` carries 29 of the
first five families; the sketch routes landed on 2.5 main after that release
and #75 recorded the 33-operation registry. The 23 C14 routes are new in 3.0,
so no installed 2.5 client builds them. `beaver.api` records every C14 row:
23 routes, six local-only refusals, the `documents.query` builder over
`search`, and the local `dict.is_system` predicate.

```bash
python -m pip install 'beaver_db-3.0.0rc1-...whl[remote]'
```

The extra installs `fastapi`, `uvicorn` and `httpx`, not `fastapi[standard]`.
It also caps `opentelemetry-api` below 1.46 while FastAPI still calls the old
`get_logger()` signature; [`PACKAGING.md`](PACKAGING.md) records the pair and
the removal condition.

```python
from beaver import AsyncBeaverDB, connect, q
from beaver.server import create_app

db = await AsyncBeaverDB("app.db").connect()
app = create_app(db, api_key="change-me")  # serve with uvicorn

async with connect("http://127.0.0.1:8000", sync=False,
                   api_key="change-me") as remote:
    settings = remote.dict("settings")
    await settings.set("theme", "dark")
    assert await settings.get("theme") == "dark"

    tasks = remote.list("tasks")
    await tasks.push("write")
    assert await tasks.get(0) == "write"

    jobs = remote.queue("jobs")
    await jobs.put({"id": 1}, priority=5)
    assert (await jobs.get()).data == {"id": 1}

    audit = remote.log("audit")
    await audit.log({"actor": "ada"}, timestamp=1.0)
    assert (await audit.range())[0].data == {"actor": "ada"}

    seen = remote.sketch("seen", capacity=100_000)
    await seen.add("member@example.com")
    assert await seen.contains("member@example.com") is True
    assert await seen.count() >= 1

    files = remote.blob("files")
    await files.put("raw", b"\x00\xffbinary\x00", {"kind": "bytes"})
    assert await files.get("raw") == b"\x00\xffbinary\x00"
    assert (await files.fetch("raw")).metadata == {"kind": "bytes"}

    notes = remote.docs("notes")
    await notes.index(id="a", body={"title": "alpha beta", "rank": 2}, fuzzy=True)
    await notes.index(id="b", body={"title": "alpha", "rank": 1})
    hits = await notes.search("alpha")
    assert [hit.document.id for hit in hits] == ["b", "a"]
    ordered = await notes.search(where=[q().rank > 0], sort={"rank": "DESC"})
    assert [hit.document.id for hit in ordered] == ["a", "b"]

    items = remote.vectors("items", dim=3, metric="cosine")
    await items.set("a", [1.0, 0.0, 0.0], {"n": 1})
    nearest, stats = await items.near([1.0, 0.0, 0.0], k=1, exact=True)
    assert nearest[0].id == "a" and stats["exact"] is True
```

The remote sketch is raw: a string is hashed as its UTF-8 bytes, without the
JSON quotes 2.5's server added, and `encoding="json"` is local-only. Membership
written through this wire is therefore not hash-compatible with data written
by a 2.5 server; the archived payload stays readable, and
[`TRANSPORT.md`](TRANSPORT.md#sketch-item-bytes-and-older-payloads) states which
bytes to pass.

The local-only declarations stay local and raise `LocalOnlyError` through the
remote proxies: dict `keys`, `values`, `items`, `dump`, `load`, `batched`; list
`dump`, `load`, `batched`; queue `dump`, `load`; log `live`, `dump`, `load`,
`batched`, `explain`, `reindex`; sketch `batched`; blob and documents `dump`,
`load`, `batched`. Vectors have no local-only row. The server has no raw SQL or
internal-manager route. [`TRANSPORT.md`](TRANSPORT.md) has the wire tables, the
31-row C14 accounting, typed failures, authentication, encrypted-dictionary
header and the remaining endpoint families under #125.


Build from this directory on Linux with CPython 3.12 or newer, Cargo, a C
linker, Maturin 1.8 or newer within the 1.x series, and the host SQLite shared
library. The verified configuration is Ubuntu 24.04 x86-64, CPython 3.12.3,
Rust 1.96.0, and the distribution's `libsqlite3.so.0`. Use an isolated venv.

```bash
python3.12 -m venv /path/to/venv
. /path/to/venv/bin/activate
python -m pip install 'maturin>=1.8,<2' pytest pytest-asyncio
maturin build --locked --interpreter "$(command -v python)" --out /path/to/wheels
python -m pip install /path/to/wheels/beaver_db-*.whl
python -m pytest -o asyncio_default_fixture_loop_scope=function tests/test_native_runtime.py
```

On Debian or Ubuntu, `libsqlite3-dev` supplies the linker name. If only the
runtime library is installed, create that name in a writable build directory
before running `maturin build` or `cargo test --locked`:

```bash
mkdir -p /path/to/build/sqlite
ln -s /usr/lib/x86_64-linux-gnu/libsqlite3.so.0 /path/to/build/sqlite/libsqlite3.so
export SQLITE3_LIB_DIR=/path/to/build/sqlite
```

Adjust the system library path to match your distribution and architecture.
The resulting Linux wheel requires the host SQLite shared library at runtime.
Its `linux` compatibility setting keeps the dependency external. Do not run
`auditwheel repair` or use a Maturin compatibility setting that vendors
SQLite, because that would give the wheel a separate copy of SQLite in the
process. The browser WASM build continues to embed its own SQLite.

```python
from io import StringIO

from beaver import AsyncBeaverDB
from pydantic import BaseModel


class Ticket(BaseModel):
    title: str
    rank: int


async def example():
    async with AsyncBeaverDB("tickets.db", connection_timeout=5.0) as db:
        tickets = db.dict("tickets", model=Ticket)
        async with db.transaction(timeout=1.0):
            async with tickets.batched() as batch:
                batch["first"] = Ticket(title="First edition", rank=1)
                batch.set("temporary", Ticket(title="Draft", rank=2), ttl_seconds=30)

        async for key, ticket in tickets.items():
            print(key, ticket.title)

        snapshot = StringIO()
        await tickets.dump(snapshot, format="jsonl")
        snapshot.seek(0)
        await db.dict("archive", model=Ticket).load(snapshot, format="jsonl")
```

Use `db.dict(name, model=None, secret=None)` for both plaintext and encrypted
dictionaries. The first operation on a secret-bearing handle authenticates an
existing namespace or initializes an empty one. Keep the handle for reuse. The
engine protects encrypted namespaces even when a caller only asks for keys or
counts. Encrypted file values interoperate with Beaver 2.5. Their keys, names,
expiration metadata, and dump contents are visible. Supply secrets at runtime.

Missing keys raise `KeyError` from `get` and `delete`. `fetch` and `pop` return
the supplied Python object for a missing key, including an object without a JSON
representation. Invalid inputs raise `TypeError`, `ValueError`, or Pydantic's
`ValidationError`. Credential failures raise `CredentialError`, a
`ValueError` subclass. Lock and lease timeouts raise `TransactionTimeoutError`,
a `TimeoutError` subclass. Finished scopes and closed connections report
`SessionClosedError`. A cancelled migration raises `asyncio.CancelledError`
after the native copy stops; on Unix, a directory-sync failure after the destination is
published raises `PublishedNotDurable`, an `OSError` subclass. Its message names
the complete destination, the parent directory whose sync failed, and the
recovery rule: verify it, then fsync that directory with OS tools or migrate
again to a new destination; it never tells you to delete or overwrite it
blindly, and no API retries only the directory sync.

`db.lock(name, timeout=None, lock_ttl=60.0, poll_interval=0.1)` takes one of
the released `__beaver_lock_waiters__` names. Each asyncio task that uses an
`AsyncBeaverLock` is its own logical owner: its own waiter row, acquired flag
and transaction binding, kept across that task's commit or rollback. Two tasks
sharing one object contend for the name; a nonowner's probe, renewal or release
matches nothing and leaves the owner's row alone. A cancelled wait removes its
row, and a task that exits while holding leaves a lease that expires after its
TTL.

A nested `db.transaction()` in the same task is the root transaction, not a
second writer, so this task's binding follows it: a lock taken inside the
nested context keeps its row when that context exits. `renew` and `release`
read the row rather than the acquired flag, so a release that rolled back with
its transaction leaves the row renewable and releasable by the same owner.
A blocking wait inside an open transaction is refused after its first poll,
because that transaction holds the writer and the holder could not release.
With the default no timeout, Beaver 2.5 never returned in that case when the
outer transaction held the row; 3.0 raises `ValueError` instead.

Every data manager carries the 2.5 base lifecycle: `locked`, `acquire`,
`release`, `renew`, `cache` and `async with manager`. The names and defaults
match the released manager base: `__lock__<kind>__<name>` with no timeout, a
60-second TTL and a 100 ms poll, and `__internal_lock__<kind>__<name>` with a
5-second timeout and TTL and a 5 ms poll. The rows live in
`__beaver_lock_waiters__` and go through the same native lock. Because the
native lock gives each task its own owner, two tasks sharing one manager
contend; the old manager's one shared flag did not.

`db.singleton(cls, name, **kwargs)` returns the one manager for a class, name
and argument shape. Every factory uses it, and the key includes the factory
arguments as on 2.5 `main`, so `db.dict("x", secret="s")` and `db.dict("x")`
are different managers. `db.cache()` and `manager.cache` return the 2.5 no-op
`DummyCache`; there is no working cache. `dict.is_system()` returns `True` for
`__metadata__`, `__security__` and `__beaver_event_registry__` without
exposing or unprotecting those rows: every operation on a reserved name still
raises `ValueError`.

`db.channel(name, model=None)` reads and writes the released
`__beaver_pubsub_log__` table. `publish` appends one message, `history(limit)`
returns the newest N oldest-first (`0` is empty, a negative limit is all),
`count` and `clear` act on one channel, and `listen()` is an async iterator.
A subscription takes a committed SQLite snapshot when it registers. It gets
one copy of each retained publication after that boundary in insertion order,
including publications in the same transaction. Earlier rows never replay,
even when clocks differ or jump. The stored wall clock still orders
`history`; timestamps can go back or forward in a live stream. Breaking the
loop, closing the generator or cancelling the task unregisters it. The queue is
unbounded, so a slow consumer grows memory and never blocks a publisher.
Delivery is local: another handle or process on the same file must read the
committed rows itself. A channel created from a transaction joins it for
publish, history, count and clear, and a rollback discards those rows; calling
`listen()` inside an open transaction raises `RuntimeError` instead of
deadlocking on the held connection. A duplicate wall-clock timestamp is nudged
by one ULP rather than raising the 2.5 integrity error.

The released table and `user_version` stay unchanged. Writable 3.0 open
adds a sequence table and insert/delete triggers. They track ordinary 2.5 and
SQLite inserts with numeric timestamps and compatible payloads, and they remove
sequence entries on delete. Clear or delete removes undelivered rows from
storage, while a copy already buffered by a subscription is still delivered.
Reusing a timestamp after delete gives the new publication a new identity.
The sequence and the row commit or roll back together. The same rules apply to
explicit and automatic mutation events. 2.5 listeners still poll by timestamp,
so the ordering fix applies only to 3.0 listeners.

Rows in the file before installation remain available as history. A read-only
handle to an older 3.0 file needs a writable open on that file before it can
subscribe. External in-place updates, trigger bypass, and writes to the
sequence table or SQLite's sequence state are outside the delivery contract.

In the [native comparison](https://github.com/syalia-srl/beaver/actions/runs/47022695660/job/143970153885),
single-row channel and event writes fell about 45% in throughput. This cost
was accepted to prevent missed publications and replay across clock changes.
The independent SQLite probe wrote 13,161 versus 25,774 WAL bytes per row for
4,000 single-row commits with 80-byte payloads and auto-checkpoint off. See
[issue #83](../../issues/83-durable-channel-publication-order.md) for latency,
storage and clear measurements and the installed-wheel check to run once the
synchronous adapter from #102 is integrated.

Whole-file snapshots must retain the order table, unique index, triggers, and
its entry in `sqlite_sequence`. See [PR #104](https://github.com/syalia-srl/beaver/pull/104)
for backup and restore integration.

Use ordinary INSERT and DELETE on the released table. A subscription is live
and in-memory, with no replay or acknowledgement after closing it.

Native on-disk databases use WAL with FULL synchronous commits. Separate
processes can read committed snapshots during a write. Writers wait their
turn by default. Pass connection_timeout or a per-transaction timeout for a
bounded wait. Use a write transaction from the start for read-modify-write.
Promoting a stale deferred snapshot raises SnapshotConflictError. End the
scope and decide whether to retry the entire application operation.

An explicit transaction belongs to the asyncio task that enters it. A nested
context in the same task shares the root transaction. If the root catches a
nested error and commits, completed nested writes commit with it. Another task
has to acquire its own lease. Cancellation that propagates out of the body rolls
back before the task exits. Commit cancellation cannot undo a commit that has
already started. Use `write=False` for an engine deferred transaction, which may
attempt writes.

When the wheel and Python's `sqlite3` module load the same system SQLite
library, they share SQLite's process-local file lock bookkeeping. A Python
build that embeds or separately loads SQLite must use a separate process to
access the same file.

Iteration reads up to 64 rows per page in key order. An iterator within a
transaction must stay in its original scope and task. Use a deferred
transaction for an iteration snapshot. Outside a transaction, later pages may
observe intervening writes. Expired records remain visible in counts,
iteration, and dumps until a lookup or deletion removes them.

`dump()` returns the Beaver 2.5 JSON object, including metadata. For file-like
output, use a writable text stream. JSON honors `indent` and JSONL requires a
stream. The client stages a complete engine snapshot before writing to the
caller stream. A sink's own write failure can leave partial output. Imports use
one engine savepoint for `append` upserts or `overwrite` replacement, including
rollback on a malformed final record. Metadata and TTLs are ignored on load.
JSONL uses bounded memory and reads one record at a time. Formatted JSON dumps
and Pydantic JSON loads materialize the document. Import readers are synchronous
and called on a blocking worker. After cancellation, the engine can release
its lease once an active read callback returns. Interpreter shutdown joins
Beaver's workers before CPython finalizes. If a read is already blocked, its
callback must return before shutdown can finish.

This wheel uses the `beaver` namespace. It preserves the released
dictionary operation signatures and the transaction context signature.
`AsyncBeaverDB` supports the database path, `connection_timeout`,
`pragma_synchronous` and `read_only` from the released constructor. A disk
database commits at WAL's NORMAL level unless `pragma_synchronous=True` asks
for FULL. Pydantic dictionaries validate and normalize values on
writes and imports as well as reads. Invalid imports roll back atomically.
Reserved namespaces, enabling encryption on populated plaintext dictionaries,
and incompatible schemas are rejected. Events, modalities beyond the four
released remote families, and SQLite constructor tunables besides
`connection_timeout`, `pragma_synchronous` and `read_only` remain outside this
slice.

### Read-only opens

`AsyncBeaverDB(path, read_only=True)` opens an existing file through SQLite's
ordinary read-only connection: shared locks, the committed WAL, and a stable
snapshot inside `transaction(write=False)`. A writer that was already open, or
one that starts after the open, reads correctly; a hot WAL, a `FULL`/`TRUNCATE`
checkpoint and a zero/header-only WAL all read. SQLite may create or map `-shm`;
the database and `-wal` are not written, no table is created and no
`user_version` is stamped, so a 0444 file in a 0555 directory opens through the explicit
`sealed=True` mode. `db.read_only` is `True` and every write raises
`BeaverReadOnlyError` before SQLite is touched. A missing file raises `FileNotFoundError`, and `:memory:`
raises `ValueError`.

`AsyncBeaverDB(..., read_only=True, sealed=True)` is the explicit immutable
contract for a source with no writer now or ever. The default never falls back
to it on a busy, recovering or permission-denied file.

A partial, historical, foreign or 1.x schema raises
`BeaverIncompatibleSchemaError` and is left byte-identical. A complete 2.5
archive is read from a private `VACUUM INTO` snapshot upgraded in a temporary
directory, including an encrypted dict and an archived sketch; the source is not
modified. See the [read-only guide](READ-ONLY-GUIDE.html) and
[validation](READ-ONLY-VALIDATION.html).

### Backup, checkpoint and restore

```python
from beaver import AsyncBeaverDB, restore_database

async with AsyncBeaverDB("live.db") as db:
    await db.backup("backup.db")
    result = await db.checkpoint("passive")
    print(result.busy, result.log_frames, result.checkpointed_frames)

await restore_database("backup.db", "restored.db", sealed=True)
```

Backup copies committed SQLite rows, including application tables and
encrypted dictionaries with their security metadata. Flush buffered sketch
adds first when they must be included. Perform handle maintenance outside
its transaction context. Backup also works on read-only handles. Checkpoint
requires a writable handle and accepts `passive`, `full`, `restart`, and
`truncate`.

Both copy methods require a new destination. Task cancellation waits for the
copy to clean up. If publication has already started, the coroutine reports
its result. Use `sealed=True` only for a writer-free source with no recovery
journal or nonempty WAL. The default opens the source with SQLite read locks.

Native opens, restore and migration resolve symlinks and raise
`AmbiguousSourceError` when an existing source reports multiple hard links.
Backup also checks the pathname of the open handle before copying. SQLite
names sidecars by pathname, so a different hard link may hold committed WAL
data. Use the writer's original pathname with its sidecars and remove extra
hard links while the database is closed. The check assumes stable paths and
accurate link counts. See the [native filesystem limits](README.md#durable-sqlite-maintenance-native).

Cancelling a backup queued behind a lease or a blocking worker finishes
without waiting for the queue to drain. After the worker starts, the caller
awaits the native outcome. On Unix, if directory sync fails after publication,
`PublishedNotDurable` names the complete destination. On Windows, backup,
restore and migration flush the staged file and use a same-volume write-through
move. The filesystem and storage stack determine crash recovery.

For C9, open a validated copy with Beaver 2.5 using `read_only=True` and use
only compatible rows. A 3.0 native sketch payload is incompatible with 2.5.
Path restore preserves the original 2.5 sketch format in its original table.
A 3.0 read-only handle over an upgraded private 2.5 view retains the old
payloads in `__beaver_sketches_v2__`; 3.0 can query those archived sketches in
read-only mode using the legacy format. The payload hashes the JSON text 2.5
produced, so pass those bytes (for example `b'"member"'`); the item encoding is
reported as `legacy_json`. See
[`TRANSPORT.md`](TRANSPORT.md#sketch-item-bytes-and-older-payloads).


### Recover a released 2.0 RC list database

`beaver.migrate.recover_real_lists(source, destination)` copies a locked
SQLite snapshot, including committed WAL data, and returns the number of list
rows converted. Supply the original single-link database with its sidecars and
a fresh destination path outside the source's sidecar names. The source
connection is read-only. SQLite uses its normal WAL shared-memory coordination.

SIGINT on the Python main thread requests cancellation through the staging
flush. The call waits for cleanup and raises `KeyboardInterrupt` if it stops
before publication. Once publication starts, it returns the row count or a
publication error. `PublishedNotDurable` means the complete destination is
visible and the directory sync failed. A second attempt at a published path
raises `FileExistsError`. SIGKILL bypasses cleanup and can leave a private
`.beaver-backup-*` directory or a published file. After the process exits,
inspect the destination before retrying and remove any abandoned staging.
Rust callers can use `recover_real_lists_with` and `MigrateCancellation`.

Native vector inserts, replacements, deletions and clears raise
`BeaverIncompatibleSchemaError` for a collection with a released 2.5 LSH
projection. Use released 2.5 to write that collection so its projection stays
usable. Native reads and writes to collections without a projection remain
available.

For a native-writable copy of one released collection, create a fresh database
and copy its value rows in one SQLite transaction. This preserves item IDs,
the original float32 BLOBs, and metadata JSON. The new database starts with
exact search and can build a native index. Keep using released 2.5 for writes
to the original collection.

```python
import sqlite3
from contextlib import closing
from pathlib import Path

from beaver import AsyncBeaverDB


async def copy_vectors(source: Path, destination: Path, collection: str):
    destination.touch(exist_ok=False)
    async with AsyncBeaverDB(destination):
        pass
    with (
        closing(sqlite3.connect(source.absolute().as_uri() + "?mode=ro", uri=True)) as src,
        closing(sqlite3.connect(destination)) as dst,
        dst,
    ):
        rows = src.execute(
            "SELECT collection, item_id, vector, metadata FROM __beaver_vectors__ "
            "WHERE collection = ?",
            (collection,),
        )
        dst.executemany(
            "INSERT INTO __beaver_vectors__ (collection, item_id, vector, metadata) "
            "VALUES (?, ?, ?, ?)",
            rows,
        )
```

Open the destination through `AsyncBeaverDB` after the copy returns. Use a
destination path under your control. This procedure copies only the named
collection's vector values. Use backup for a full database snapshot.

### Raw application SQL

`AsyncBeaverDB.connection` and every manager's `connection` are a bounded view
of the engine's one SQLite connection, for application tables stored beside
beaver's managers. It mirrors the aiosqlite lifecycle applications use:

```python
async with AsyncBeaverDB(path) as db:
    conn = db.connection
    await conn.executescript("CREATE TABLE app(id INTEGER PRIMARY KEY, data BLOB)")
    await conn.execute("INSERT INTO app(data) VALUES (?)", (b"\x00\x01",))
    async with await conn.execute("SELECT id, data FROM app") as cursor:
        row = await cursor.fetchone()
        assert row["data"] == b"\x00\x01"
```

`execute`, `executemany` and `executescript` return an `AsyncBeaverCursor` with
`fetchone`, `fetchmany`, `fetchall`, async iteration, `rowcount`, `lastrowid`,
`description`, `arraysize` and an async context manager. `row_factory` defaults
to `sqlite3.Row` (the wheel's `Row` equivalent), accepts `None` for tuples, or a
callable that receives `(cursor, tuple)`. Parameters may be positional
sequences or mappings; `None`, `bool`, `int`, `float`, `str`, `bytes`,
`bytearray` and `memoryview` are accepted, and rows preserve null and blob
values. As in 2.5, the connection is in SQLite autocommit mode outside
`db.transaction()`. Use `async with db.connection.execute(sql, parameters) as cursor:`
or await the same call and close the cursor explicitly. Fetch and iteration step
incrementally and release the engine lease between batches. `fetchall()` still
returns a list of all remaining rows. Cancelling an operation interrupts SQLite
at the next progress-handler check.
Manager operations can run while a `RETURNING` cursor is open. If a manager
needs a savepoint, Beaver finishes the write statement and keeps its unread
rows in a temporary file until the cursor consumes them or closes. The spill
limit is 256 MiB per process of encoded rows across 16 simultaneously live files.
Only cursors that actually spill count. Exhaustion raises `SqlSpoolLimitError`. A failed
drain prevents the manager operation from starting. The original cursor reports
the drain error on fetch and close. A prior autocommit write can still commit
when its SQLite statement finishes. A managed transaction controls whether its
writes commit or roll back.

SQLite computes and buffers the entire `RETURNING` result during its first
step. The file limit bounds Beaver's spill storage. Fetch batches bound the
number of rows converted at once, and `fetchall()` collects all remaining rows.
Spilling preserves SQLite's row delivery order. SQLite does not guarantee any
particular SQL order for `RETURNING`. Native spills contain plaintext, use
private temporary files (owner-only permissions on Unix), and close when
consumed, cancelled, or explicitly retired.

`commit()` and `rollback()` are no-ops outside a transaction and refuse
a managed one.

Inside `async with db.transaction()` the same task's raw statements join that
session. A nested scope shares the root transaction, an exception or
cancellation rolls it back, and `executescript` never issues an implicit
`COMMIT`; a script inside the transaction rolls back with it. Outside a
transaction every statement autocommits. Another task waits for the active
lease, so there is no second writer.

The raw view is local only: no server route or remote client exposes it. It
denies `BEGIN`/`COMMIT`/`ROLLBACK`, savepoints, `ATTACH`/`DETACH`, pragmas with
a value and writes or DDL that name a `__beaver_*` table. Read-only and sealed
opens keep SQLite's enforcement and raise `BeaverReadOnlyError` for raw writes.
`connection.close()` retires that view, not the database; after `db.close()`
old views and cursors raise `SessionClosedError`.
