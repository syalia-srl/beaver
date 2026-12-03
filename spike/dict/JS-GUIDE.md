# Beaver dictionary in a browser worker

The [browser list guide](LIST-JS-GUIDE.html) covers lists and mixed transactions.

Serve `web/beaver.js` and `web/pkg/` from HTTPS or localhost. Import the
module inside a dedicated module worker. The worker owns the SQLite
connection and Origin Private File System (OPFS) sync access handles. The
page can send application messages to the worker using `postMessage`.

```javascript
// In the page
const worker = new Worker("./preferences-worker.js", {type: "module"});
```

```javascript
// In preferences-worker.js
import {AsyncBeaverDB} from "./web/beaver.js";

const db = await new AsyncBeaverDB("/preferences.db", {timeoutMs: 5000}).connect();
const preferences = db.dict("preferences");
await preferences.set("theme", {mode: "dark"});
await db.transaction(async tx => {
    await tx.use(preferences).set("theme", {mode: "light"});
    await tx.dict("state").set("configured", true);
});
for await (const [key, value] of preferences.items({pageSize: 16})) {
    // Consume one entry at a time.
}
await db.close();
```

Reuse a single open database instance per path in one worker. The browser
commits with SQLite's FULL synchronous level: OPFS keeps a rollback journal
rather than a write-ahead log, where NORMAL can leave a commit half written
after a crash, so there is no level to lower. Use one
active worker per origin/storage partition for a persistent database pool.
The pool uses exclusive browser access handles. Simultaneous workers or tabs
sharing the pool are unsupported. Close the database before terminating its
worker for an orderly shutdown. A new worker on the same origin can reopen
committed data after termination. OPFS is subject to browser quotas, origin
clearing and eviction. The filename is a virtual SQLite path in the OPFS
VFS, so `getFileHandle("preferences.db")` on the OPFS root will not open the
database. Disk paths are literal names of 1–499 UTF-8 bytes. SQLite `file:`
URIs, NUL bytes, and names ending in `-journal` are reserved. Use `:memory:`
for a database that disappears on close.

Keep one live connection per disk path in the worker. A second instance
connecting to a path that is already open receives `STORAGE_ERROR`. Close
its owner before reopening it. Beaver grows the OPFS pool as more database
names and rollback journals need slots. SQLite calls wait during growth.
If the browser refuses storage, the open reports `STORAGE_ERROR` with the
underlying OPFS error when slot allocation fails.

## Values and dictionary methods

Keys are strings, including `""`. Names must be nonempty; the engine reserves
its system namespaces. Strings must contain well-formed Unicode. Values
accept null, booleans, strings, dense arrays, plain objects and finite JS
numbers. Integer numbers must be in `[-(2**53 - 1), 2**53 - 1]`. Fractional
numbers use JavaScript's floating-point rounding and negative zero is written
as zero. BigInt, `undefined`, functions, symbols, accessors, class instances
and cycles are rejected. Objects accept arbitrary property names, including
`$serde_json::private::Number`. The same number limits apply to imported
JSON and JSONL. An export as JSON text can carry exact native numbers that
cannot be returned as JS Number values or loaded through the browser API.

- `set(key, value, ttlSeconds?, {signal}?)`, `get(key, {signal}?)`,
  `delete(key, {signal}?)`, `contains(key, {signal}?)`, `count({signal}?)`
  and `clear({signal}?)` return promises. Use `undefined` for `ttlSeconds`
  to pass a signal without a TTL. `fetch(key, fallback?, {signal}?)` and
  `pop(key, fallback?, {signal}?)` accept a portable JSON fallback and
  default to null. A stored null is an ordinary value.
- Positive finite TTLs are measured in seconds. A replacement with no TTL
  removes the old TTL. As in Python 2.5, `get`, `fetch` and `pop` treat an
  expired key as missing and remove it. Membership, counts, iteration and
  exports see physical rows until removal.
- `setBatch(iterable, {signal}?)` takes `[key, value, ttlSeconds?]` arrays.
  `batched(async batch => { batch.set(key, value, ttlSeconds); }, {signal}?)`
  buffers writes and snapshots each value when it is added. Both methods
  apply a single engine batch in input order. The last duplicate key wins.
- `items()`, `keys()` and `values()` are async iterables. Pass
  `{pageSize, signal}` for 1–1024 rows per page (default 64). Default
  `for await (const key of dictionary)` iterates keys. Rows follow SQLite
  BINARY key order. Pages outside a transaction can observe intervening
  changes. Iterate through a transaction-scoped handle for a single
  snapshot. Breaking iteration releases the page and holds no extra lease.

## Sketches

`db.sketch(name, {capacity, membership, count, encoding, flushEvery})` returns
an approximate set: a Bloom filter, HyperLogLog registers, or both, in one
blob. Naming neither error keeps both parts at 1%; naming `membership` or
`count` turns the other part off, so `db.sketch("senders", {count: 0.005})`
builds a counter without the filter. The name must be nonempty.

Items are hashed as the bytes they are. A raw sketch accepts strings and
`Uint8Array`, `ArrayBuffer` or typed arrays; an `encoding: "json"` sketch
accepts portable JSON values and hashes canonical JSON with sorted keys.

- `add(item, {signal}?)`, `addMany(items, {signal}?)`, `contains(item,
  {cached, signal}?)` and `containsMany(items, {cached, signal}?)` fold and
  test items. `cached: true` skips the revision read for a loop that is the
  only writer.
- `count({signal}?)` returns the estimate. `stats({signal}?)` returns
  `exists`, `bytes`, `pending`, `revision`, `saturated`, `capacity`,
  `encoding`, a `bloom` block (`bits`, `k`, `fill`, `fp_at_capacity`,
  `membership_error`) and an `hll` block (`p`, `m`, `error`, `estimate`).
- `merge(other, {signal}?)` folds another sketch of the same shape into this
  one. `flush({signal}?)` writes the pending addends in one transaction.
  `clear({signal}?)` deletes the rows, and `toBytes({signal}?)` returns the
  stored blob after flushing.
- A read of a name that does not exist answers empty and writes nothing.
  Only `add`, `addMany`, `merge`, `flush`, `clear` and `toBytes` write.
- A sketch is not part of a transaction yet: `tx.sketch(...)` throws. Call it
  on the database outside the callback.

Addends wait for a window of 10,000 or one second, whichever comes first,
checked at the start of each call. Call `flush()` before closing the worker
when the last addends must reach the file.

## Authentication

`await db.encryptedDict(name, secret, {signal}?)` opens an authenticated
handle or creates an empty encrypted namespace. Retain the handle for reuse.
The JS dictionary object has no enumerable credential state. Keep the
secret within the worker where possible and avoid logging it. Beaver retains
native authenticated handles until their owning database or transaction
scope closes. `tx.use(dictionary)` binds an authenticated or plaintext
handle to the transaction without reauthenticating. `tx.encryptedDict(...)`
can initialize encryption as part of the current transaction. The same
engine as Python handles encryption, authentication and metadata. Names,
keys, TTLs and exports remain visible. A populated plaintext namespace
cannot be converted by this API.

## Transaction callbacks and cancellation

Use `db.transaction(callback, {write, timeoutMs, signal})`. The default
`write: true` acquires a write transaction. `write: false` starts a deferred
transaction, which can still attempt a write. `timeoutMs` bounds acquisition,
not callback duration. Zero attempts acquisition without waiting. Regular
operations use the database's timeout when acquiring a connection. Use
`tx.dict(name)`, `tx.encryptedDict(...)` or `tx.use(dictionary)` inside the
callback and await calls in the intended order. An outer handle contends for
the connection even when called from within the callback. Scope handles
become invalid once their callback exits. `tx.transaction(callback)` opens
a nested scope over the same root, so catching an inner failure can leave
its completed writes eligible for the root commit. A thrown error from the
root callback, or abort before root commit, rolls the root back.

Pass an `AbortSignal` to cancel a pending engine acquisition or operation.
Aborting a transaction releases its scope even if the callback is waiting on
unrelated JS work. That JS work can still run, but its scoped handles are
closed. The worker cannot dispatch a new abort event during synchronous
SQLite, serialization or encryption work. Once commit or file publication
starts, cancellation cannot undo it. Worker termination relies on SQLite
recovery to discard uncommitted changes when the next worker opens the file.

Rejections expose `error.code`. `MISSING_KEY` is used for missing or expired
lookups and missing deletes. `INVALID_DATA` covers invalid input, including
malformed dumps and out-of-domain numbers. Encryption failures distinguish
`CREDENTIALS_REQUIRED`, `INCORRECT_CREDENTIALS`, `PLAINTEXT_DICTIONARY`,
`SECURITY_METADATA` and `INVALID_CIPHERTEXT`. Other engine codes include
`LOCK_TIMEOUT`, `SESSION_CLOSED`, `CANCELLED`, `UNSUPPORTED_SCHEMA` and
`STORAGE_ERROR`. Browser file APIs can also reject with a DOM exception.

## JSON and JSON Lines

```javascript
const dir = await navigator.storage.getDirectory();
const file = await dir.getFileHandle("preferences.jsonl", {create: true});
await preferences.dump({format: "jsonl", sink: file});
await preferences.load(await file.getFile(), {format: "jsonl", strategy: "append"});
```

`dump({format, sink, signal})` defaults to `"json"` and returns UTF-8 text as
a JS string when `sink` is omitted. A `FileSystemFileHandle` sink uses the
browser's staged writable file and publishes on successful close. An export
or abort before close preserves existing sink contents. Acquire the file
handle separately. Creating a new destination handle can leave an empty file
if the subsequent dump fails. Exporting from inside a transaction can publish
that scope's uncommitted view, and a later database rollback does not retract
that already-published file.

`load(source, {format, strategy, signal})` takes a UTF-8 string, `Uint8Array`,
`Blob` or `File`. A JSON document has an `items` array and optional metadata.
JSONL has one `{"key": ..., "value": ...}` object per nonblank line. TTLs
are omitted. `"overwrite"` is the default. `"append"` upserts and the last
duplicate wins. The engine imports the full input under one savepoint,
including restoration of the original dictionary on a malformed final
record. Import stages input bytes in memory and export stages output bytes
in memory. Arbitrary readers, writable streams and async stream adapters
are outside this API.

The browser uses callback scopes and string or file interchange. Python
2.5 uses task-owned contexts, accepts arbitrary fallback objects and
supports Pydantic conversion. Python's JSON dump without a file returns a
mapping and its JSONL dump requires a file. JS supports either format with
or without a file handle. Its paged scans guarantee BINARY order and its
imports are all-or-nothing. Events and a synchronous facade are deferred.

## Build and verify

Run from `spike/dict` using Rust's `wasm32-unknown-unknown` target, Clang's
WASM backend and the `wasm-bindgen` CLI version in `Cargo.lock` (0.2.130).
The browser test requires Python Playwright and Chromium. Set `CHROMIUM`
to use an existing headless shell binary. The harness serves the WASM and
runs a worker under localhost with a fresh browser profile.

```bash
# Build the worker module and run the Chromium contract
CC_wasm32_unknown_unknown=clang-18 cargo build --locked --target wasm32-unknown-unknown
wasm-bindgen --target web --out-dir web/pkg \
  "${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/debug/beaver_dict.wasm"
python tests/browser.py
```

Run `python tests/pool_browser.py` from this directory after generating the
WASM package and installing the browser test dependencies. The test uses
Chromium's origin quota override to force an actual OPFS allocation error.


## Local SQL

Use `db.connection` for application tables in the worker's OPFS database.
Calls inside a transaction use `scope.connection`, including connections
obtained from managers on that scope.

```javascript
await db.connection.executescript("CREATE TABLE app(id INTEGER PRIMARY KEY, label TEXT)");
await db.transaction(async scope => {
    await scope.connection.execute("INSERT INTO app VALUES (?, ?)", [1, "example"]);
});
const cursor = await db.connection.execute("SELECT id, label FROM app");
try {
    for await (const [id, label] of cursor) console.log(id, label);
} finally {
    await cursor.close();
}
```

Rows are arrays. SQL integers outside JavaScript's safe integer range use
`bigint`, and BLOBs use `Uint8Array`. Parameters may be arrays or named
records. The cursor fetches bounded batches on the same connection. An
`AbortSignal` is observed while waiting for the lease and between batches.
The worker has a five-second SQLite VM progress deadline for each native call.
Manager operations can run while a `RETURNING` cursor is open. If a manager
needs a savepoint, Beaver finishes the write statement and keeps its unread
rows in a temporary file until the cursor consumes them or closes. The spill
limit is 64 MiB per worker of encoded rows across 16 simultaneously live files.
Only cursors that actually spill count. Exhaustion raises `SQL_SPOOL_LIMIT`. A failed
drain prevents the manager operation from starting. The original cursor reports
the drain error on fetch and close. A prior autocommit write can still commit
when its SQLite statement finishes. A managed transaction controls whether its
writes commit or roll back.

SQLite computes and buffers the entire `RETURNING` result during its first
step. The file limit bounds Beaver's spill storage. Fetch batches bound the
number of rows converted at once, and `fetchall()` collects all remaining rows.
Spilling preserves SQLite's row delivery order. SQLite does not guarantee any
particular SQL order for `RETURNING`. Spills contain plaintext in the origin's
private OPFS storage. A failed OPFS spool close raises
`SQL_SPOOL_RECOVERY_REQUIRED`. Close the database and terminate the worker.
Open the database in a new worker so the OPFS pool can recover temporary files.
Transaction control, attachments, configuration writes and access that
modifies Beaver storage are denied. Browser database opens are read-write.
