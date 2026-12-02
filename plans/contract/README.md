# Beaver 3.0 release contract: checks and evidence

The page is `plans/2026-11-30-beaver-3.0-contract-inventory.html`. It is
generated from `page_body.html` and the AST manifest; do not hand-edit the rows.

## What each file is

| File | Purpose |
|---|---|
| `inventory.py` | AST manifest of the public 2.5 Python surface. Asserts 103 manager operations, 9 inherited base operations, 6 batch scopes, 18 magic idioms and the row counts; emits `data-op`, `data-path` as `path:line`, `data-test` and `data-status` for every row. It reads the locked FastAPI/Starlette pair from `uv.lock`, parses the router prefixes from `beaver/server.py`, and parses the browser methods and Rust functions by scope, so the headline counts are not hand-written. |
| `build_page.py` | Renders the page; inserts every generated table, the locked pair and the checked `<div id="surface-counts">`. |
| `page_body.html` | Prose and section structure, with `{{...}}` row and count markers. |
| `page.css` | The inline aegis-ink stylesheet, including the fonts. |
| `probe_25.py` | Runs every 2.5 manager operation on a temporary synthetic file. |
| `probe_inherited.py` | Runs the nine inherited operations, the six batch scopes and the magic idioms. |
| `probe_30.py` | Runs every present 3.0 Python manager operation. |
| `probe_files.py` | Drives the 2.5/3.0 file matrix: application_id, user_version, 1.x migration, sketch move-aside, encrypted dict, sanitized consumer fixture and sync idioms. |
| `probe_errors.py` | Compares observed returns and errors, including atomicity of all six `load` operations. |
| `probe_exports.py` | Compares installed 2.5, main 2.5 and the 3.0 wheel exports and `import *`. Its check set is shared with `check_exports.py`. |
| `check_exports.py` | Gates the export lane: the fresh JSON must carry the complete check set, be well formed, and fail only `wheel_exports_three` or nothing. `--self-test` exercises 14 missing, stale, malformed, crashed, renamed and additional-failure inputs. |
| `probe_routes.py` | Enumerates `app.openapi()` on 2.5 main and installed 2.5.0, compares main with the manifest, and records `http_requests: 0`. A wire row is `enumerated`, never `executed`. |
| `probe_wal.py` | A separate live writer, a committed hot WAL, 2.5 read-only and writable opens, snapshots, a post-checkpoint control and a fresh schema-in-WAL case. Asserts the returned hot values, the post-checkpoint values and the fresh immutable schema, and rejects a tampered observation. Records Python/SQLite/aiosqlite/beaver versions and a scope statement. |
| `probe_auto_events.py` | The 72-case automatic mutation-event oracle. Runs each public mutation and each of the six `load()` imports against installed 2.5 or the 3.0 wheel on a fresh file, opens the manager's bus, and records the event rows in order with the envelope id and timestamp checked for shape. `spike/dict/tests/test_auto_events_differential.py` runs both and asserts exact parity. |
| `spike/dict/tests/test_auto_events.py` | Wheel-boundary fault injection: an event-only trigger failure commits the mutation without the row, a partial multi-event sequence keeps the events that wrote, an explicit emit error propagates, a `RAISE(ROLLBACK)` fault is not reported as success, and an explicit transaction commits or rolls back the pair. |
| `spike/dict/tests/test_auto_events_typed.py` | The #85 handoff: a typed manager's automatic event carries raw metadata on the untyped manager bus, while `db.events(name, model=...)` keeps typed validation. |
| `spike/dict/benchmarks/auto_events_cold_compare.py` | Alternates parent and head wheels over three cold-path 256 KiB runs, hashes both wheels, the fixed payload and every JSONL output, and records per-case medians. |
| `mutation_test.py` | Copies the tree, proves the clean page check passes, then deletes `AsyncBeaverBase.on`, adds a base method, changes a signature and shifts every `dicts.py` line by one. Each must fail. The working tree is never edited. |
| `run_evidence.sh` | Re-runs every lane and writes sanitized files to `evidence/`. `set -euo pipefail`; measures the loaded FastAPI/Starlette pair against `uv.lock`, validates the export JSON and its exit code, and pins the cargo suite summaries. |

The shared-core coverage lane is separate from `run_evidence.sh`:
`coverage/log_core.sh` includes the graph, lock, channel and events modules.
The current native plus Node WASM union pin is **9,923/9,923 lines and
1,496/1,496 branches over 33 modules**, measured on the read-only clients,
their extended-code journal mapping, legacy sketch reads and automatic-event sources at `4db8c73`
and recorded in `evidence/channel_coverage.txt`. The
earlier owner-policy measurement at `6a17a4a` recorded 8,312/1,292 in
`evidence/lock_coverage.txt`; that file is historical and must not be quoted
as the current pin. A WASM build can
keep an uncounted, unnamed coverage record for an unused inline function, which
made `llvm-cov` 22.1.2 reject the whole object as `malformed instrumentation
profile data: function name is empty`; the collector prunes exactly those
records before export and the exact union total guards the rows.

## Reproduce

```bash
# manifest, page rows, the drift self-test and the export-gate self-test
make contract-check

# all lanes; PY25 and PY30 are interpreters with 2.5 and the 3.0 wheel;
# PY25_OVERLAY is the directory with the uv.lock FastAPI/Starlette pair
PY25=... PY30=... PY25_OVERLAY=... CHROMIUM=... bash plans/contract/run_evidence.sh
```

The installed-wheel job (`.github/workflows/core-coverage.yml`) runs the
automatic-event, typed-manager and differential suites and records
`wheel_provenance.txt` (head commit, wheel name, SHA-256) as an artifact. To
test one branch without widening the pull-request trigger:

```bash
gh workflow run core-coverage.yml --ref <branch> \
  -f lanes=wheel -f benchmark=true
```

`lanes=wheel` skips the Rust, reference, evidence and coverage jobs;
`lanes=reference` runs only the installed-2.5 exchange suites and fails unless
the interpreter reports `beaver-db==2.5.0` and the pinned
`7 suites, 14 passed` summary appears; `lanes=evidence` builds the wheel and
the browser package, creates the 2.5 and 3.0 interpreters with the locked
FastAPI/Starlette overlay, and runs `plans/contract/run_evidence.sh` end to
end. `benchmark=true` adds the alternating 256 KiB parent/head lane. The
benchmark parent defaults to `a2ecd14` and can be overridden with
`parent_sha`.

`make contract-check` runs the row/count check (including the visible Rust
suite summaries, the shared-core pin, the C14/C2 totals and unique displayed
evidence IDs), an exact page rebuild check, the mutation self-test and the
export-gate self-test. It does not run the Rust suites, the wheel suite,
coverage or the browser probes; those lanes write the evidence first. The
`evidence` lane in the public workflow executes that whole script and uploads
its regenerated `plans/contract/evidence` directory. The evidence files are
sanitized: `<worktree>`, `<PY25>`, `<PY30>`, `<target>` and `<temp>` replace
machine paths. No downstream checkout, user database or credential is
committed.

## Locked baseline

`tests/unit` is green on the pair pinned by `uv.lock`: FastAPI 0.120.4 and
Starlette 0.49.3, measured by `evidence/pytest25-versions.txt`, 376 passed.
An independent newer environment (FastAPI 0.165.0 / Starlette 1.10.0) produces
five failures because the tests assert on the private `app.routes` shape; it
collects the same 376 tests (371 pass + 5 fail). `app.openapi()` still reports
the same routes, now recorded by `probe_routes.py`. The dependency ceiling and
the route assertions are implementation backlog, not contract evidence. The
two Python coverage lanes are below 100%: 2.5 covers 3,328 of 3,761 statements
(88.49%; coverage prints 88%), 3.0 covers 1,620 of 1,686 (96.09%; coverage
prints 96%). Browser and whole-port coverage were not run. See sections 12 and
15 of the page.
