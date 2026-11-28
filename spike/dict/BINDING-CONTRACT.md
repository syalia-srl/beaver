# Rust dictionary binding contract

The `beaver_dict` crate is the dictionary engine for both bindings. The
`python` and browser adapters in this directory still exercise the original
spike interface. New adapters should use the typed methods below.

## Opening and dictionary handles

- Call `Database::open(path)` or `Database::open_with_timeout(path, duration)`.
  The default connection acquisition timeout is five seconds. Use `:memory:`
  for an ephemeral database. On browser WASM, install the SQLite VFS before
  opening and run the engine in a dedicated worker. Release all database
  handles to close the connection.
- Call `db.dict(name)` for a plaintext handle. Its first operation validates the
  name and checks whether credentials are required. Call
  `db.encrypted_dict(name, secret).await` to authenticate an encrypted
  namespace or initialize an empty namespace. Use
  `session.encrypted_dict(name, secret).await` for initialization inside an
  existing transaction. Keep authenticated handles to avoid deriving a key
  for every operation. The engine checks authenticated handles against the
  current database metadata on every operation.
- New encrypted namespaces use the Beaver 2.5 PBKDF2-HMAC-SHA256 and Fernet
  format. Values are encrypted. Names, keys, TTLs, and exported values are
  visible. Encryption setup refuses a populated plaintext namespace.
- The engine owns `__metadata__`, `__security__`, and
  `__beaver_event_registry__`. User dictionary operations on these names fail.
  The file must use the supported SQLite dictionary schema. Legacy Beaver
  tables, future schema versions, and incompatible dictionary layouts fail
  during open.

## Values, TTL, and batching

- Use `set`, `get`, `fetch`, `pop`, `delete`, `contains`, `count`, and
  `clear` on `Dictionary`. A key is a string, including the empty string.
  Names and keys compare by SQLite BINARY collation. Values are
  `serde_json::Value`, including null. `get` and `delete` report
  `Error::Missing` for absent keys. `fetch` and `pop` accept a caller-supplied
  default. Use `set_typed` and `get_typed` for Rust Serde types.
- `set` and `set_batch` accept optional positive finite TTL seconds. Setting
  a key without a TTL removes its previous TTL. `get`, `fetch`, and `pop`
  treat an expired row as missing and remove it. As in 2.5, `contains`,
  `count`, iteration, and dumps see the physical row until it is deleted.
  `delete` can remove an expired row that is still present.
- Collect a binding batch as `Vec<SetEntry>` and call `set_batch` once.
  Entries apply in input order in one savepoint. A failed batch leaves the
  surrounding transaction available for subsequent operations.

## Transactions and cancellation

- Call `db.transaction().await` for a write root. Use
  `db.session_with_timeout(Some(true), duration).await` for a per-call
  acquisition timeout. `Some(false)` begins a deferred transaction and can
  acquire a read snapshot on the first read. A deferred transaction can
  attempt writes. A busy SQLite upgrade or commit returns `LockTimeout`.
- Use `tx.dict(name)` or `dict.in_session(&tx)` for every operation inside
  the root. The latter keeps the dictionary's authenticated credentials.
  An operation on the outer database waits for the connection lease.
- Call `tx.finish(true).await` to commit or `tx.finish(false).await` to roll
  back. Await completion before reporting success. Dropping the last root
  session rolls back. Scoped dictionaries and child sessions do not keep a
  dropped root open. Wait for outstanding operations before finishing a
  scope. Concurrent calls sharing one session have no ordering guarantee.
- Within a binding's owning task or callback, use `tx.nested().await`. A nested
  scope shares the root transaction. Its `finish(true)` and `finish(false)`
  close the child without applying any database commit or rollback. If an
  inner error propagates out of the outer scope, roll back the root. If the
  outer scope catches it and commits, completed inner writes are committed.
- Dropping a pending acquisition cancels the wait. The engine rolls back a
  BEGIN that succeeded after the caller stopped waiting. Native database work
  runs on Tokio's blocking pool. A canceled operation checks for cancellation
  before committing its savepoint. Cancellation cannot interrupt a
  synchronous I/O callback or reverse a commit that has already started.
  Browser WASM executes SQLite work synchronously in the worker. The binding
  owns AbortSignal handling and worker lifecycle.

## Iteration and interchange

- Use `items_cursor(PageSize::DEFAULT)` and call `next_page().await` until an
  empty page. Alternatively, call `items_page` or `keys_page` repeatedly,
  passing the final key as the next exclusive bound. Project the value from
  each item for a values iterator. The range is 1–1024 rows per page. Memory
  scales with the page and the size of its values. Outside a transaction,
  pages can observe intervening changes. Keep a deferred transaction alive
  for a consistent snapshot and finish it when iteration ends or is dropped.
  The spike's `items`, `keys`, and `values` convenience calls collect all rows.
- Call `import(format, strategy, reader)` with an owned, buffered synchronous
  `BufRead`. Call `export(format, writer)` with an owned `Write`. These entry
  points process one record at a time and hold one database snapshot.
  `Format::Json` uses the 2.5 `metadata` and `items` envelope and requires one
  `items` array. `Format::JsonLines` uses one `{"key":...,"value":...}` object
  per nonblank line. Import ignores metadata and TTLs. Duplicate keys use
  their last imported value. Append upserts keys. Overwrite clears first.
  A failed or canceled import rolls back the complete savepoint.
- On native targets `export_file(format, destination)` writes a sibling
  temporary file and atomically replaces the destination on success. Generic
  exports flush the sink and return it on success. Stage output before
  publishing it if the destination must survive a failed export. Call
  `export_staged(format, output)` to use a binding-provided `StagedOutput`.
  The engine calls its `publish` method only after successful export. On
  WASM the binding supplies a synchronous reader or staged output, for example
  through OPFS worker I/O. Async JS streams require an adapter or external staging.

## Binding-owned behavior

Match on the public `Error` variants for exceptions or rejection codes.
Preserve the distinction between a missing key, a timeout, a closed session,
a credential error, and invalid data. Carry language-specific values and
defaults at the boundary. Python owns Pydantic conversion, task ownership,
events, sync facades, and mapping semantics. JS owns number conversion,
worker and handle lifecycle, and cancellation. A JS Number cannot represent
every integer the engine can store. Public manager locks, remote APIs,
read-only database opens, and other modalities are outside this slice.

The Rust regression suite runs with `cargo test --locked`. To exercise
interchange against the published release, set `REFERENCE_PYTHON` to a Python
interpreter with `beaver-db[security]==2.5.0`, then run
`cargo test --locked --test engine released_25_encryption_and_dump_exchange -- --ignored`.
