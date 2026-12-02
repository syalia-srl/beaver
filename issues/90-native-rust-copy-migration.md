---
number: 90
title: "Native Rust copy migration for 1.x archives, with 2.5-compatible output"
state: open
labels:
- enhancement
- documentation
---

# Native Rust copy migration for 1.x archives

## Problem

`beaver.migrate` is the only 1.x entry point, and it is Python plus the 2.5
engine. The 3.0 native core refuses 1.x tables (`Error::LegacySchema`) and can
only reach old data through the 2.5 intermediate copy. A Rust-only user has no
supported way to create that copy, and there is no proof that a copy made
without the 2.5 engine preserves what 2.5 preserved.

The released 2.5 surface has three calls (`plan_migration`,
`migrate_database`, `format_report`), a `beaver migrate` CLI with `--dry-run`
and `--output`, and 13 unit cases. Contract C8 fixes the chain as
1.x -> 2.5 -> 3.0; D6 and D20 add the sketch payload and live-WAL constraints.

## Proposal

- One native Rust copy migrator in `spike/dict/src/migrate.rs` that writes a
  genuine 2.5-schema file. It resolves the source once, reuses the core's
  read-only open in one transaction for the plan and the row stream, uses
  `fracdex::between` keys and typed errors, and writes no `VACUUM INTO`
  snapshot to a system temporary directory.
- The source is never written. A live WAL is read through SQLite's own lock and
  snapshot, not by copying the main file beside its sidecar. Sealed media is
  never inferred from permissions, a symlink's location or sidecar sizes: the
  generic call refuses with recovery instructions, and `immutable=True` is an
  explicit writer-free contract that still refuses a hot journal or a non-empty
  WAL.
- Dry run and inspection mirror 2.5's report: per-store counts, split-brain
  sides, rebuilt indices, dropped tables, WAL size, legacy version and the
  exact `format_report` text.
- The destination is a private staging file in the destination directory,
  committed, fsynced, chmodded to the caller's umask, published with a
  no-clobber operation, and its parent directory is fsynced. A failed run
  leaves no destination; a SIGKILL can leave a private
  `.beaver-migrate-*.db` scratch file, never the destination. An existing
  destination is refused, never overwritten, including dangling symlinks,
  hardlinks and directories.
- Unsupported shapes are refused before a write: no legacy tables, a partial
  archive missing `beaver_dicts` or `beaver_lists`, split-brain, unexpected
  legacy columns, a destination that exists.
- The native copy releases the GIL and checks a cooperative cancellation token
  at each batch and immediately before the link. A cancellation that wins
  leaves no destination; a publish that wins returns the completed report.
- `beaver_spike.migrate` exposes the 2.5 names (`plan_migration`,
  `migrate_database`, `format_report`) over the Rust functions; formatting
  only, no migration logic in Python.
- A small archived-sketch reader fix in `Sketch::count`: a legacy payload
  truncates its estimator the way 2.5 did (999 for the 1,000-member fixture),
  while a native 3.0 sketch still rounds (1,000).

## Delivery

1. Rust engine and report (`src/migrate.rs`), with the 2.5 schema DDL and the
   copy/refusal logic.
2. Python compatibility module (`python/beaver_spike/migrate.py`) and the
   native bindings.
3. Rust unit and integration tests, including a multi-chunk archive, a live
   WAL, a symlinked canonical WAL, a writer descriptor across `chmod`, a
   crashed writer's hot journal, source-sidecar hashes, permissions,
   cancellation on both sides of the publish boundary, the concurrent publish
   race, destination aliases and every refusal.
4. Differential lane: installed `beaver-db==2.5.0` `migrate_database` and the
   Rust migrator on the same synthetic 1.x fixture; compare the semantic
   contents and the rendered report; read both copies through installed 2.5
   and the 3.0 wheel; open the Rust copy with `beaver_dict::Database`.
5. Measured line and branch coverage for the native-only module, pinned in
   `coverage/migrate_core.py` and reported separately from the shared-core
   union because migration is native-only. An opt-in fault/provenance lane
   runs the installed wheel through the SIGKILL and cancellation cases.
6. Docs and STATUS rows; `rift check` and the contract checks stay green.

## Non-goals

- A direct 1.x -> 3.0 format. C8 keeps 2.5 as the intermediate shape.
- In-place migration.
- Migrating ephemeral 1.x tables (`beaver_lock_waiters`, `beaver_pubsub_log`)
  or cache bookkeeping.
