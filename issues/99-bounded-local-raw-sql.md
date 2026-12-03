---
number: 99
title: "3.0: bounded local raw-SQL compatibility on one connection"
state: open
labels:
- enhancement
---

# Bounded local raw SQL on the 3.0 engine

## 1. Summary

2.5 exposes `AsyncBeaverDB.connection` and `AsyncBeaverBase.connection`, both an
`aiosqlite.Connection` on the engine's single connection. Applications use it
for application-owned tables in the same `.db`, beside beaver's managers:
`execute`, `executemany`, `executescript`, async cursors, fetch and iteration,
and the explicit `db.transaction()` scope. The 3.0 Rust core and the
`beaver_spike` wheel have no such surface, so an application table can only be
reached through a second, uncoordinated `sqlite3` connection.

Add a bounded, local-only raw-SQL view that shares the 3.0 connection mutex and
session. Raw SQL joins `db.transaction()` when one is open in the current task;
outside one, each statement keeps SQLite's autocommit behaviour. The view is
never exposed by `@expose`, the REST server or the remote client.

## 2. Public surface

Rust, in `beaver_dict`:

- `SqlParam::{Null, Integer, Real, Text, Blob}` and
  `SqlArguments::{default, positional, named}`.
- `SqlRows { columns, rows, changes, last_insert_rowid }`.
- `Database::sql_execute`, `Database::sql_executemany`,
  `Database::sql_executescript`.
- The same three methods on `Session`; they run in that session's transaction,
  including a nested session, and roll back with it.
- `Database::sql_cursor` and `Session::sql_cursor` open an incremental
  statement. `SqlCursor::fetch` reads up to 64 rows per lease and
  `SqlCursor::close` finalizes the statement. Close transaction cursors before
  finishing the session.

JavaScript in the OPFS worker:

- `db.connection`, `scope.connection` and manager `.connection` expose
  the same local authorization policy, with async cursor reads, iteration and
  explicit close. Use `scope.connection` inside a transaction callback.

Python, in `beaver_spike`:

- `AsyncBeaverDB.connection` returns an `AsyncBeaverConnection` on the same
  database; every data manager exposes `manager.connection` through the
  existing manager mixin, without adding cache, lock or `Secret` parity
  (issue #97 owns the broader manager lifecycle).
- `AsyncBeaverConnection.execute`, `executemany`, `executescript`, `cursor`,
  `commit`, `rollback` and `close`; `row_factory`; async context manager.
- `AsyncBeaverCursor.execute`, `executemany`, `executescript`, `fetchone`,
  `fetchmany`, `fetchall`, `close`, `rowcount`, `lastrowid`, `description`,
  `arraysize`, `connection`, async iteration and async context manager.
- `Row` is the mapping row used when `row_factory` is `sqlite3.Row`; `None`
  gives plain tuples and a callable receives `(cursor, tuple)`.

## 3. Semantics and limits

- One connection. The raw view calls the same `Database`/`Session` operation
  path as the managers, so it waits on the same connection lease and a request
  is serialized with every other request on that database. It never opens a
  second handle to the file and never starts a second writer.
- Inside `async with db.transaction()` in the same task, raw statements run on
  that session; an exception or cancellation rolls the transaction back. A
  nested transaction shares the root. Outside, statements autocommit as in
  SQLite.
- `executescript` does not issue an implicit `COMMIT`; inside a managed
  transaction every statement stays in it, and a rollback removes all of them.
- Parameters are positional sequences or mappings. Supported values are
  `None`, `bool`, `int`, `float`, `str`, `bytes`, `bytearray` and
  `memoryview`; rows return `None`, `int`, `float`, `str` and `bytes`.
- The bounded surface denies, through SQLite's authorizer and typed errors:
  `BEGIN`/`COMMIT`/`ROLLBACK`, savepoints, `ATTACH`/`DETACH`, pragmas with a
  value, and writes or DDL that name a `__beaver_*` table. Applications own
  their own tables; they do not reach into beaver's storage from raw SQL.
- A read-only or sealed open keeps SQLite's read-only enforcement and reports
  `BeaverReadOnlyError`; no raw write is exempt. The file stays byte-identical
  under a sealed open.
- `connection.close()` retires that view, not the database: the database owns
  the connection. After `db.close()`, any outstanding view or cursor raises
  `SessionClosedError`.
- `connection.commit()` and `rollback()` are no-ops outside a transaction and
  refuse a managed transaction, which only its owner can finish.

## 4. Acceptance

- Rust unit tests on a temporary database create an application table, round
  trip text, integer, real, `NULL` and `BLOB`, run `executemany` and a
  multi-statement script, and verify a separate SQLite reader sees committed
  rows.
- Rust tests prove transaction rollback for raw SQL, mixed raw and manager
  writes in one transaction, nested scopes, cancellable raw writes and
  concurrent serialization.
- Installed-wheel tests do the same through `AsyncBeaverConnection` and
  `AsyncBeaverCursor`, including the async context manager, fetch/iteration,
  row factories, `Row` mapping, close and generation semantics.
- Read-only and sealed tests read application tables, refuse writes with
  `BeaverReadOnlyError`, and keep the database digest unchanged. A live writer
  and a read-only reader on one file see each other's committed rows.
- The final PR runs the core Rust suites and the installed wheel suite in the
  remote `core-coverage` workflow, with the new tests in the native coverage
  lane. The OPFS worker integration test exercises the JavaScript binding.

## 5. Out of scope

- A remote or CLI raw-SQL endpoint.
- A second connection, connection pooling or a separate writer.
- `cache`, manager locks, `Secret`, singleton factories and the rest of issue
  #97.
- Arbitrary transaction control, savepoints, pragmas with values, attached
  databases, writes to beaver's `__beaver_*` tables, user-defined SQL
  functions and extension loading.
