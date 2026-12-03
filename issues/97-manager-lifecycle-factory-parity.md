---
number: 97
title: "3.0 wheel: manager lifecycle and factory parity (singleton cache, cache stub, dict.is_system)"
state: open
labels:
- enhancement
---

### 1. Summary

Close the bounded lifecycle/factory gap between the released 2.5 manager base
(`beaver/manager.py`, `beaver/core.py`) and the 3.0 Python wheel
(`spike/dict/python/beaver_spike`). The wheel already carries the data
operations and the events portal; it does not carry the base lifecycle every
2.5 manager inherits, the argument-sensitive factory cache, the no-op cache, or
`dict.is_system`.

Bounded scope: the Python facade plus the one new Rust predicate it needs. No
raw SQL or raw connection access, no `Secret`, no index administration, no
export/import row, no migration, no server/CLI/browser work.

### 2. Why now

The contract page counts 103 public 2.5 manager operations and a separate
nine-operation inherited base. The 3.0 wheel covers the data operations but
`dict.is_system` is the one 2.5 operation absent from the wheel, and the base
surface (`locked`, `cache`, `acquire`, `release`, `renew`, the async context)
is absent from all eleven families. The downstream consumer uses the manager
lock as the cross-process mutex around a read-modify-write; a wheel that lacks
it cannot replace the 2.5 facade even where the data operations are present.

The factory cache is also part of the public contract: 2.5 `main` keys
`singleton` on `(cls, name, frozen kwargs)` after issue #43. Installed 2.5.0
still keys only `(cls, name)`, so it is the negative control, not the target.

### 3. What ships

- `spike/dict/src/dictionary.rs`: `is_system_name` and `Dictionary::is_system`.
  `validate_namespace` uses the same predicate, so the reserved names stay
  refused on every operation.
- `spike/dict/src/python.rs`: the `is_system_name` pyfunction and
  `Dict.is_system`.
- `spike/dict/python/beaver_spike/lifecycle.py`: the 2.5 lifecycle over the
  Rust lock, with the released names and defaults:
  `__lock__<kind>__<name>` (no timeout, 60 s TTL, 0.1 s poll) and
  `__internal_lock__<kind>__<name>` (5 s timeout/TTL, 0.005 s poll).
  Wheel operations that took the internal lock in 2.5 take the same named
  lease around their native writes. Blocking queue reads take the lease only
  during each dequeue attempt, so producers can write while the queue is empty.
  The public lease remains explicit and independent of the internal lease.
- `spike/dict/python/beaver_spike/__init__.py`: `AsyncBeaverDB.singleton`,
  the `_freeze` key, every factory routed through it, `cache()` and the
  `dict.is_system` shim. `close()` clears the manager cache.
- `spike/dict/python/beaver_spike/cache.py`: the 2.5 no-op `DummyCache` and
  `CacheStats`. No cache table and no invalidation protocol are invented.
- `spike/dict/tests/test_python_lifecycle.py`: all eleven families,
  contention, per-task ownership, transaction scope, cancellation, the
  argument-sensitive cache, the no-op cache and reserved-name protection.
- `spike/dict/tests/test_python_lifecycle_differential.py`: the installed
  2.5.0 differential, including the two deliberate differences (installed
  2.5.0's non-argument-sensitive cache; 2.5's writable reserved names).
- `plans/contract/probe_lifecycle_surface.py`: the positive/negative surface
  probe. It exits 1 on the parent wheel and 0 on this wheel.
- Contract rebaseline: `probe_30.py` adds `dict.is_system`, so the wheel is
  118 operations with zero of the 103 absent, and the Rust surface gains one
  manager method and one free function. The shared-core coverage pin is
  re-measured by the remote coverage lane.

### 4. Deliberate differences

- The manager lock follows `AsyncBeaverLock`'s per-task owner. Two tasks that
  share one manager contend instead of sharing one row as they did in 2.5.
  This is the lock slice's recorded owner policy; the base methods delegate to
  it rather than reimplementing 2.5's `_acquired` flag.
- The native lock tracks the last known lease deadline. Expired ownership
  reports false and renewal cannot revive an expired row. External
  administrative clears and transaction rollback can invalidate the local
  status sooner, so acquire, release and renewal consult the shared table.
- The reserved dictionary names are refused on every operation. 2.5 allowed
  writes to `__metadata__`, `__security__` and `__beaver_event_registry__`;
  `is_system` still reports them exactly as 2.5 did.
- `connection` is not added to the wheel: there is no raw connection surface.

### 5. Out of scope

Raw SQL/connection (separate worker), `Secret`, index administration and
export rows, migration (PR #95 is migration-only), and any change to the 103
manager-operation denominator beyond the one wheel row this closes.

### 6. Tests and evidence

- Installed wheel: `pytest tests/test_python_lifecycle.py` and the full
  `tests/test_*.py` suite.
- Installed 2.5.0: `pytest tests/test_python_lifecycle_differential.py`.
- Negative control: the same surface probe on the parent wheel lists the
  missing rows and exits 1.
- Rust: `cargo test --release --locked --lib` and `--test engine`.
- Contract: `probe_30.py` regenerated, `make contract-check`, and the
  `shared-core-coverage` remote lane for the new coverage pin.
