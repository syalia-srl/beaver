---
number: 88
title: "3.0: open a database read-only on the Rust and Python clients (sealed files, hot-WAL refusal)"
state: open
labels:
- enhancement
---

# Read-only opens on the 3.0 clients

## 1. Summary

2.5 exposes `read_only=True` on `AsyncBeaverDB` and `BeaverDB` (#55). The 3.0
public clients do not: `beaver_dict::Database` and
`beaver_spike.AsyncBeaverDB` always open as writers. A writable open creates
missing side tables, sets a journal mode and may move 2.5 sketches aside, so a
sealed file or a file in a read-only directory cannot be opened at all. The
2.5 `read_only` property and `BeaverReadOnlyError` have no 3.0 counterpart.

The 3.0 contract records the gap in the "3.0 open mode" row. D20 records why
`immutable=1` alone is not enough: with a live writer, a committed WAL frame
can be invisible and a schema that exists only in the WAL reads as empty, with
no error. The read-only open therefore refuses a pending WAL instead of
returning a stale view.

## 2. Public surface

- `Database::open_read_only(path)` and
  `Database::open_read_only_with_timeout(path, timeout)` in the Rust core,
  plus `Database::read_only()`. One mode, no extra variants.
- `read_only: bool = False` on `beaver_spike.AsyncBeaverDB`, the `read_only`
  property and `BeaverReadOnlyError` in `beaver_spike`.
- The browser/JS client is a later slice.

## 3. Open and enforcement

A file with no pending WAL opens as `file:<absolute path>?immutable=1` with
`SQLITE_OPEN_READ_ONLY`: no journal change, no `synchronous` pragma, no table
creation, no `user_version` stamp and no sidecar. `initialize(connection,
false)` is the only bootstrap. A missing, partial, historical, foreign or 1.x
schema is refused with the incompatible-schema error before a write. A 2.5
sketch payload is refused and is not moved.

A non-empty `-wal` (more than the 32-byte header) or `-journal` raises
`BeaverReadOnlyError` / `Error::PendingWal` or `Error::HotJournal` before
SQLite opens the file. The supported hand-off is the D20 gate: coordinate the
writers, checkpoint with zero pending frames
(`PRAGMA wal_checkpoint(TRUNCATE)`), and prevent writes through the copy, or
hand over a validated SQLite-aware consistent backup.

Every write returns `BeaverReadOnlyError` / `Error::ReadOnly` before SQLite
runs it: manager operations, direct mutations, read-write transactions and
write sessions, locks, automatic mutation events, imports and sketch buffers.
The owner checks the database flag, so a read-only session handed a write by a
manager reports beaver's error rather than SQLite's deferred
`attempt to write a readonly database`. Sketch adds and merges are refused
when they happen, not at a later flush.

## 4. Acceptance

- Sealed 0444 file in a 0555 directory reads dict, list, queue, log, blob,
  graph, lock, document, vector, sketch and channel rows; the file and every
  sidecar stay byte-identical.
- External Rust fixture (`tests/readonly.rs`) and installed-wheel suite
  (`tests/test_python_readonly.py`) cover the same modes.
- Hot WAL from a live writer is refused with no digest change; after
  `wal_checkpoint(TRUNCATE)` the same open reads the committed row.
- Partial, foreign, historical and 1.x schemas are refused without mutation.
  An existing 2.5 file is refused read-only while partial and unchanged; after
  one writable 3.0 open it reads read-only.
- Source and fixture SHA-256 digests are asserted in the tests; the read-only
  guide, validation page and contract rows are updated.

## 5. Out of scope

The browser read-only open, a direct 1.x → 3.0 read-only path, and any change
to the writable upgrade of a 2.5 file.
