# Beaver 3.0 release contract: checks and evidence

The page is `plans/2026-11-30-beaver-3.0-contract-inventory.html`. It is
generated from `page_body.html` and the AST manifest; do not hand-edit the rows.

The [combined measurement](https://github.com/syalia-srl/beaver/actions/runs/47104462338)
used `ee55da1`. The [C9 run](https://github.com/syalia-srl/beaver/actions/runs/47104473134)
validated the exact wheel with SHA-256
`430fd02f916eeb6fd846fcb68d4d240eb4e91497f44341b4eb54f8ab075336e7`.
The hot WAL case verifies the channel ordering table, both triggers, the channel
index, the sequence high-water mark after deletion, and live delivery after restore.

The postmerge pubsub probe used the [wheel built from `87b344d`](https://github.com/syalia-srl/beaver/actions/runs/47104449918/artifacts/15716608914)
with SHA-256 `18320dc8d498512e53a76e2f7d7ffc560229cad0f056f854a17bcf0c33ceca68`
and an isolated installation of Beaver 2.5.0. It passed the memory registration
checks and received three externally produced deliveries on each subscription,
followed by one marker.

## What each file is

| File | Purpose |
|---|---|
| `inventory.py` | AST manifest of the public 2.5 Python surface. Asserts 103 manager operations, 9 inherited base operations, 6 batch scopes, 18 magic idioms and the row counts; emits `data-op`, `data-path` as `path:line`, `data-test` and `data-status` for every row. It reads the locked FastAPI/Starlette pair from `uv.lock`, parses the router prefixes from `beaver/server.py`, and parses the browser methods and Rust functions by scope, so the headline counts are not hand-written. |
| `build_page.py` | Renders the page; inserts every generated table, the locked pair and the checked `<div id="surface-counts">`. |
| `build_page.py` | Renders the page; inserts every generated table, the locked pair, the checked `<div id="surface-counts">`, and the run/job links from `evidence/head_run_identity.txt`. It refuses an unreplaced `{{...}}` or `__...__` marker. |
| `cargo_summary.py` | Derives each cargo lane's suite/passed/failed/ignored totals from the top-level `Running` blocks, ignoring the result lines child test processes print inside a parent block. It appends that summary and refuses an edited, appended, duplicated or absent summary. `--tests` names the library target separately because it selects the library suite too. |
| `wheel_payload.py` | Hashes every wheel member except RECORD and the SBOM. It compares the installed-wheel and fault-lane payloads so two different whole-wheel hashes are never called equal. |
| `collect_run_identity.py` | Reads the uploaded cargo, wheel and coverage artifacts and writes `evidence/head_run_identity.txt`, the run/job ids the page cites. |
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
| `spike/dict/tests/test_python_migrate_faults.py` | The installed-wheel migration fault lane: a forced directory-sync failure asserts `PublishedNotDurable` and its complete destination; cancellation at every batch boundary and repeated cancellation capture the event-loop exception handler and fail on any unobserved Future exception, proving no destination before publish and the completed report after it. |
| `spike/dict/benchmarks/auto_events_cold_compare.py` | Alternates parent and head wheels over three cold-path 256 KiB runs, hashes both wheels, the fixed payload and every JSONL output, and records per-case medians. |
| `spike/dict/benchmarks/list_migration_cost.py` | Builds one synthetic 1.x archive per size and runs the parent and head release wheels in separate interpreters. Records wall time, peak RSS, destination bytes, copied key bytes and longest key, the ordered-value digest and the unchanged source hash. |
| `mutation_test.py` | Copies the tree, proves the clean page check passes, then deletes `AsyncBeaverBase.on`, adds a base method, changes a signature and shifts every `dicts.py` line by one. Each must fail. The working tree is never edited. |
| `run_evidence.sh` | Re-runs every lane and writes sanitized files to `evidence/`. `set -euo pipefail`; measures the loaded FastAPI/Starlette pair against `uv.lock`, validates the export JSON and its exit code, and appends each cargo summary through `cargo_summary.py`. The evidence lane sets `SKIP_EVIDENCE_PAGE_CHECK=1` because it regenerates the evidence before the docs commit that quotes it. |

The shared-core coverage lane is separate from `run_evidence.sh`:
`coverage/log_core.sh` includes the graph, lock, channel and events modules.
The combined native plus Node WASM union pin is **10,447/10,447 lines and
1,568/1,568 branches over 33 modules**, recorded with the source digests in
`evidence/channel_coverage.txt`. The optional native HTTP client
(`src/client.rs`, behind the `remote` feature) is outside this union and is
exercised by the external packaged-crate consumer. The C9 lane validates the exact CI-built wheel. The shared coverage workflow
also collects separate native backup and migration reports. Separate native SQL
coverage is recorded in
`evidence/sql_coverage.txt`. The installed-wheel SQL and manager lifecycle
cases and explicit Chromium results are in `evidence/pytest30_sql_lifecycle.txt`
and `evidence/sql_chromium.txt`. The installed-wheel registration check used a
separate Beaver 2.5.0 producer at measured revision `ee55da1`. Its output is in
`evidence/pubsub_registration.txt`. The
earlier owner-policy measurement at `6a17a4a` recorded 8,312/1,292 in
`evidence/lock_coverage.txt`; that file is historical and must not be quoted
as the current pin. A WASM build can
keep an uncounted, unnamed coverage record for an unused inline function, which
made `llvm-cov` 22.1.2 reject the whole object as `malformed instrumentation
profile data: function name is empty`; the collector prunes exactly those
records before export and the exact union total guards the rows.

## Cargo summaries

`cargo test --release --locked --lib` runs one library harness. `cargo test
--release --locked --tests -- --test-threads=1` selects every target whose
manifest sets `test = true`, and that includes the library target: its result
line comes first and its 518 tests are part of the 722 total. The committed
summary therefore reads `24 suites (1 library + 23 integration), 722 passed, 0
failed, 26 ignored`; the 1 suite is the library harness, not an integration
suite. `cargo_summary.py --self-test` proves the checker rejects a hand-edited
final total, a second appended summary, a missing summary and a removed suite
result line. `make contract-check` runs that self-test before the page check.

`coverage/write_channel_coverage.py` writes
`evidence/channel_coverage.txt` from the measured manifest and gate TSVs. It
records the measured commit, the public run and job, the per-module combined
totals, and one SHA-256 per shared source. The checker recomputes every source
digest from the tree and requires the per-module rows to sum to the pin, so a
copied pin with stale digests or run identity cannot pass.

The page and `evidence/head_run_identity.txt` cite the run and job that
produced each number. When the measured commit is followed by a docs-only
commit, the evidence keeps the measured SHA and the page says so; the source
digests still identify the measured tree.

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
`wheel_provenance.txt` (head commit, wheel name, SHA-256, run and job) plus
`wheel_payload.txt`. The evidence job downloads that tested wheel instead of
building a third one, and the provenance job compares its payload with the
fault-lane wheel in `wheel_payload_comparison.txt`. To
test one branch without widening the pull-request trigger:

```bash
gh workflow run core-coverage.yml --ref <branch> \
  -f lanes=wheel -f benchmark=true
```

`lanes=wheel` skips the Rust, reference, evidence and coverage jobs; the
`evidence` lane therefore also runs the wheel job so it can install the tested
wheel;
`lanes=reference` runs only the installed-2.5 exchange suites and fails unless
the interpreter reports `beaver-db==2.5.0` and the pinned
`7 suites, 14 passed` summary appears; `lanes=evidence` builds the wheel and
the browser package, creates the 2.5 and 3.0 interpreters with the locked
FastAPI/Starlette overlay, and runs `plans/contract/run_evidence.sh` end to
end. `benchmark=true` adds the alternating 256 KiB parent/head lane. The
benchmark parent defaults to `a2ecd14` and can be overridden with
`parent_sha`.

`lanes=migration` rebuilds the parent commit and the head wheel and runs
`spike/dict/benchmarks/list_migration_cost.py` at 1k/8k/30k/60k parent and
1k/8k/30k/60k/120k head; it uploads `list_migration_cost.json`,
`list_migration_cost.md` and the wheel provenance.

`make contract-check` runs the cargo-summary self-test, the row/count check
(including the visible Rust suite summaries, the shared-core pin and source
digests, the C14/C2 totals and unique displayed evidence IDs), an exact page
rebuild check, the mutation self-test and the export-gate self-test. It does not run the Rust suites, the wheel suite,
coverage or the browser probes; those lanes write the evidence first. The
`evidence` lane in the public workflow executes that whole script and uploads
its regenerated `plans/contract/evidence` directory. The evidence files are
sanitized: `<worktree>`, `<PY25>`, `<PY30>`, `<target>` and `<temp>` replace
machine paths. No downstream checkout, user database or credential is
committed.

## Locked baseline

`tests/unit` is green on the pair pinned by `uv.lock`: FastAPI 0.120.4 and
Starlette 0.49.3, measured by `evidence/pytest25-versions.txt`, 378 passed.
An earlier independent run on FastAPI 0.165.0 and Starlette 1.10.0 had
371 passes and five failures in tests that assert on the private
`app.routes` shape. `app.openapi()` still reports
the same routes, now recorded by `probe_routes.py`. The dependency ceiling and
the route assertions are implementation backlog, not contract evidence. The
two Python coverage lanes are below 100%: 2.5 covers 3,335 of 3,767 statements
(88.53%, rounded to 89%) and 3.0 covers 2,422 of 2,586 (93.66%, rounded to 94%).
Browser integration probes ran in Chromium. Browser coverage and whole-port
coverage remain unmeasured. See sections 12 and 15 of the page.
