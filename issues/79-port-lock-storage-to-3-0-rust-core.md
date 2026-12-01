---
number: 79
title: "Port lock storage to the 3.0 Rust core: four operations, factory, async wait and 2.5 contention"
state: open
labels:
- enhancement
---

### 1. Summary

Port the lock modality to the 3.0 shared Rust core (`spike/dict`): the released
`__beaver_lock_waiters__` storage, the four `AsyncBeaverLock` operations
(`acquire`, `release`, `renew`, `clear`), the `lock()` factory and the
transaction-scoped form. This is the storage and wait slice only; browser,
CLI, server and remote adapters are the next phase.

Bounded scope: the Rust engine plus the Python wheel adapter needed to prove
parity, multi-process mutual exclusion and cross-runtime files. No new lock
features, no schema change, no 2.5 release.

### 2. Why now

The contract inventory (`plans/2026-11-30-beaver-3.0-contract-inventory.html`,
C2) lists lock as local-only by decision with no 3.0 counterpart: four public
2.5 operations and the primitive every manager's public lock is built from.
It is the last storage-only local manager with a released table. The 2.5
implementation polls inside a transaction and stamps `requested_at` before the
insert (issue #38); the Rust port must wait without holding a SQLite
transaction and still order waiters by arrival.

### 3. What ships

- `spike/dict/src/lock_schema.rs`: create and validate the released
  `__beaver_lock_waiters__` table, `idx_lock_expires` and `idx_lock_waiter_id`;
  refuse a foreign shape before repairing an index.
- `spike/dict/src/lock.rs`: `Lock` over the shared `Owner` operation path
  (database or transaction), with `acquire`, `renew`, `release`, `clear`,
  `acquired`, `LockOptions`, plus `Database::lock`/`lock_with` and
  `Session::lock`/`lock_with`.
- `spike/dict/src/python/locks.rs`, `Db::lock`, `Tx::lock` and the
  `beaver_spike` Python wrapper (`AsyncBeaverLock`, `db.lock()`) with the 2.5
  signature and defaults.
- Rust unit, integration, multi-process and exchange tests, and a wheel
  contract probe.
- A lock exchange test that alternates installed 2.5 and the Rust engine over
  one file while both hold, wait and release, and proves unrelated tables are
  row-identical.
- The lock modules in the pinned shared-core coverage gate, with re-rolled
  line and branch counters.
- A repeatable native benchmark (`examples/lock_bench.rs`) and one committed
  result line, plus a 2.5/3.0 wheel comparison.
- Contract-matrix rows updated with executed 3.0 evidence, the Rust mapping
  and the lock factory row.

### 4. Behaviour to preserve (measured on 2.5.0)

- Rows are `(lock_name, waiter_id, requested_at, expires_at)` keyed by
  `(lock_name, requested_at)`; the two indexes are created on every 2.5 open.
- A waiter is inserted, then polls the front of the queue by `rowid`; rows
  whose `expires_at < now` are deleted first. The first inserted live waiter
  acquires. `acquire()` on a handle that already holds the lock returns `True`
  without inserting a second row.
- `block=False` returns `False` on the first miss and removes its row;
  `timeout` is measured from before the insert and checked after the poll, so
  `timeout=0` may still acquire a free lock.
- `renew(ttl)` returns `False` unless this instance holds the lock and updates
  only its own row. `release()` is a no-op unless this instance holds the lock
  and deletes only its own row. `clear()` deletes every row for the name,
  returns whether any row was deleted and sets the caller's acquired flag to
  `False`.
- A crashed holder's row expires after its TTL and the next waiter cleans it.
  The lock is not reentrant across handles: a second handle waits or fails.
- Lock names are non-empty strings. The 2.5 manager names
  (`__lock__<kind>__<name>` and `__internal_lock__<kind>__<name>`) are ordinary
  names to this primitive; the 5-second internal-lock settings are ordinary
  options.
- Inside a 2.5 transaction the insert is a nested savepoint. 3.0 keeps that
  scope, refuses a *blocking* wait while an outer transaction is open (the
  write transaction would block the holder's release), and lets a rollback
  discard the row.

### 5. Acceptance

- `cargo test --locked --lib` and `--tests` are green on the shared target.
- The 3.0 wheel suite covers the four operations, the factory, the defaults and
  cancellation cleanup.
- The exchange test performs at least four alternating opens (2.5 → Rust → 2.5
  → Rust) on one file, proves each side sees the other's held lock, covers a
  crashed 2.5 holder and a Rust release, asserts the unrelated dict/list/log
  rows and finishes with `PRAGMA integrity_check = ok`.
- A multi-process test starts independent processes, admits exactly one holder
  at a time, and proves an expired holder and a cancelled waiter do not block
  the queue.
- `coverage/log_core.sh` still pins an exact 100% line and branch union with the
  lock modules included.
- `make contract-check` passes with the lock rows showing the Rust and 3.0
  Python evidence and the wheel totals derived from the executed probe.
- No change to the 2.5 package, no release, no browser/remote adapter.

### 6. Out of scope

Browser binding, CLI, REST server, remote client, sync facade, lock metrics or
owner tokens beyond `waiter_id`, and any change to the 2.5 package.
