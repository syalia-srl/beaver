---
number: 77
title: "Port graph storage to the 3.0 Rust core: nine operations, factory, transaction scope"
state: open
labels:
- enhancement
---

### 1. Summary

Port the graph modality to the 3.0 shared Rust core (`spike/dict`): the
`__beaver_edges__` storage, all nine 2.5 operations, the `graph()` and
`graphs()` factories and transaction-scoped access. This is the storage slice
only; browser, CLI, server and remote adapters are the next phase.

Bounded scope: the Rust engine plus the Python wheel adapter needed to prove
parity and cross-runtime files. No new modality features, no schema change, no
2.5 release.

### 2. Why now

The contract inventory (`plans/2026-11-30-beaver-3.0-contract-inventory.html`,
C2) lists graph as local-only by decision with no 3.0 counterpart: nine public
2.5 operations, no Rust implementation. Graphs are one of the remaining
unported modalities, and the storage is the smallest one that still exercises
metadata models, directed traversal, composite keys and transaction scoping.

### 3. What ships

- `spike/dict/src/graph_schema.rs`: create and validate the released
  `__beaver_edges__` table and `idx_edges_target` index; refuse a foreign shape.
- `spike/dict/src/graph.rs`: `Graph` over the shared `Owner` operation path
  (database or transaction), with `link`, `unlink`, `linked`, `get`, `children`,
  `parents`, `edges`, `count`, `clear`, plus `Database::graph` and
  `Session::graph`.
- `spike/dict/src/python/graphs.rs`, `Db::graph`, `Tx::graph` and the
  `beaver_spike` Python wrapper (`AsyncBeaverGraph`, `Edge`, `db.graph()` and
  `db.graphs()`).
- Rust integration tests, a graph coverage suite and the wheel contract probe.
- A graph exchange test that alternates installed 2.5 and the Rust engine over
  one file and proves unrelated tables are row-identical.
- The graph modules in the pinned shared-core coverage gate, with re-rolled
  line and branch counters.
- A small repeatable native benchmark (`examples/graph_bench.rs`) and one
  committed result line.
- Contract-matrix rows updated with executed 3.0 evidence and the Rust mapping.

### 4. Behaviour to preserve (measured on 2.5.0)

- Directed edges keyed by `(collection, source, target, label)`; linking the
  same key replaces the row and its metadata; different labels between the same
  pair are separate edges.
- `children`/`parents`/`edges` return duplicates when several labels connect the
  same pair, and ignore an empty label filter.
- Traversal order follows the primary-key order: `children` and `edges` by
  `(target, label)`, `parents` by `source`; an explicit `ORDER BY` keeps it
  deterministic, including out-of-order parents `z`, `a`, `m` reading back as
  `a`, `m`, `z`.
- `get` raises `KeyError` with `Edge not found: <source> -[<label>]-> <target>`;
  `linked` returns `False`; `unlink` and `clear` are idempotent; `link` and
  `clear` return `None`.
- Metadata is raw JSON text in the row. 2.5 stores `None` and `{}` as `NULL`,
  `edges()` returns `metadata=None`, and `get()` on a NULL-metadata edge raises
  `TypeError` without a model and `ValidationError` with one (both accidents of
  the 2.5 parser). The 3.0 adapter returns `metadata=None` in both cases and
  records the difference.
- A model passed to `graph(name, model=...)` validates only on read, as in 2.5.
- Writes inside `db.transaction()` join the transaction and roll back together.

### 5. Acceptance

- `cargo test --locked --lib` and `--tests` are green on the shared target.
- The 3.0 wheel suite covers the nine operations and both factories.
- The exchange test performs at least four alternating opens (2.5 → Rust → 2.5
  → Rust) on one file, asserts the edges and unrelated dict/list/log rows, and
  finishes with `PRAGMA integrity_check = ok`.
- `coverage/log_core.sh` still pins an exact 100% line and branch union with the
  graph modules included.
- `make contract-check` passes with the graph rows showing the Rust and 3.0
  Python evidence; the two Rust counts in `run_evidence.sh` are re-pinned.
- No change to the 2.5 package, no release, no browser/remote adapter.

### 6. Out of scope

Browser binding, CLI, REST server, remote client, sync facade, `dump`/`load`,
events for graph operations, and any change to the 2.5 package.
