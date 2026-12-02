---
number: 88
title: "3.0: open a database read-only on the Rust and Python clients"
state: open
labels:
- enhancement
---

# Read-only opens on the 3.0 clients

## 1. Summary

2.5 exposes `read_only=True` on `AsyncBeaverDB` and `BeaverDB` (#55). The 3.0
public clients must open a file without changing it, whether a writer is still
active or the file is sealed media. The important distinction is the promise:

- the **default** mode uses SQLite's own read-only connection, so SQLite takes
  shared read locks, reads the committed WAL, and gives a read transaction a
  stable snapshot;
- **sealed** mode is the caller's explicit assertion that no writer exists now
  or ever, and is the only mode that opens `immutable=1`.

An implicit `immutable=1` on a mutable file is not a read-only mode. With a live
writer it can omit committed WAL frames or see a schema that exists only in the
WAL, with no error (contract D20). The default therefore never selects it and
never falls back to it when a lock, recovery or permission check fails.

## 2. Public surface

- `Database::open_read_only(path)` and
  `Database::open_read_only_with_timeout(path, timeout)` in the Rust core,
  plus `Database::read_only()`.
- `Database::open_sealed_read_only(path)` and
  `Database::open_sealed_read_only_with_timeout(path, timeout)` for the
  explicit immutable contract.
- `read_only: bool = False` and `sealed: bool = False` on
  `beaver_spike.AsyncBeaverDB`; `sealed=True` requires `read_only=True`. The
  `read_only` property and `BeaverReadOnlyError` remain.
- The browser/JS client is a later slice.

## 3. Open and enforcement

The default open is a plain `SQLITE_OPEN_READ_ONLY` connection on the path.
`initialize(connection, false)` is the only bootstrap: no table creation, no
`user_version` stamp, no journal-mode change and no `synchronous` pragma. SQLite
may create or map `-shm`; that is its coordination sidecar, not a user-data
write. The database and `-wal` are not written.

A missing, partial, foreign, historical or 1.x schema is refused before a write.
A complete 2.5 archive is copied with `VACUUM INTO` into a private temporary
directory, upgraded there, and read from that copy; the source and its sidecars
stay byte-identical. Archived 2.5 sketches are read through their original
SHA-1/MD5 payload, including `count()` and `contains()`.

Sealed mode opens `file:<absolute path>?immutable=1`, takes no lock and creates
no `-shm`. The caller must also have checkpointed any `-wal` or `-journal`:
`immutable=1` ignores pending sidecars by design. The mode is never inferred
from 0444/0555, sidecar size or a failed locked open.

A failed read snapshot is typed, not retried with immutable: a hot `-journal`
is `Error::HotJournal`, a permission or wrong-type sidecar is
`Error::ReadOnlyUnavailable`, and a lock that outlives the timeout is
`Error::LockTimeout`. In Python they are `BeaverReadOnlyError` or
`TransactionTimeoutError`. SQLite's own extended code decides the journal
case: only `SQLITE_READONLY_ROLLBACK` means a rollback is needed. A zero-byte
journal, and a stale one SQLite ignores, fail for the shared snapshot instead
and stay `ReadOnlyUnavailable`; the retired size check could not tell them
apart.

Every write returns `BeaverReadOnlyError` / `Error::ReadOnly` before SQLite
runs it: manager operations, direct mutations, read-write transactions and
write sessions, locks, automatic mutation events, imports and sketch buffers.
The owner checks the database flag, so a read-only session handed a write by a
manager reports beaver's error rather than SQLite's deferred
`attempt to write a readonly database`.

Reads that would otherwise write stay reads:

- an expired TTL row is absent from `get`/`fetch` and is not deleted;
- encrypted metadata is authenticated with the caller's secret and is never
  initialized; missing and wrong secrets keep their typed errors;
- indexed logs consult the existing manifest or scan, and never declare fields;
- `vectors.calibrate` persists a curve, so it is a write and is refused.

## 4. Acceptance

- A sealed 0444 file in a 0555 directory reads dict, list, queue, log, blob,
  graph, lock, document, vector, sketch and channel rows through the explicit
  sealed mode and creates no sidecar. The default mode reports a typed
  `ReadOnlyUnavailable` there because SQLite cannot map `-shm`; a 0444 database
  in a writable directory reads through the default mode, which may map
  `-shm` and a zero-length `-wal`.
- Cross-process Rust tests cover a writer that starts after the open, an
  already-open writer, a zero/header-only WAL, hot WAL, `FULL` and `TRUNCATE`
  checkpoints, transaction snapshot versus successive autocommit reads, 0444/0555,
  unusual paths, a sidecar of the wrong type and a hot `-journal`.
- The installed wheel covers the same public surface and reads a real 2.5
  archive, including an encrypted dict and a sketch, without modifying it.
- Partial, foreign, historical and 1.x schemas are refused without mutation.
- Source and fixture SHA-256 digests are asserted in the tests; the read-only
  guide, validation page and contract rows are updated.

## 5. Out of scope

The browser read-only open and a direct 1.x → 3.0 read-only path. A 2.5 archive
is read only through the private snapshot; no writable upgrade of the source is
implied.

## 6. Known difference: archived sketch counts

`Sketch::count` rounds the shared estimator (`estimate.round()`), while 2.5's
`count()` is `len(self._sketch)`, which truncates it (`int(E)`). A 2.5-shaped
payload whose estimate falls between two integers therefore reads one higher
under 3.0 than under the released 2.5 package. Both are within the estimator's
error band and the count is documented as approximate, so this read-only slice
does not change the rounding rule. `plans/contract/probe_legacy_count.py` stores
1,000 members in a 2.5 sketch, reads both packages and fails if the delta is
more than one unit; for 1,000 stored members the committed evidence reads 999
through installed 2.5 and 1,000 through the 3.0 wheel, a delta of one. Exact parity for archived payloads, if wanted, belongs to the 2.5
compatibility pass, where the truncation is applied to the legacy shape only and
the 3.0 shape keeps its current value.
