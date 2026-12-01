# Beaver 3.0 release contract: checks and evidence

The page is `plans/2026-11-30-beaver-3.0-contract-inventory.html`. It is
generated from `page_body.html` and the AST manifest; do not hand-edit the rows.

## What each file is

| File | Purpose |
|---|---|
| `inventory.py` | AST manifest of the public 2.5 Python surface. Asserts 103 manager operations, 9 inherited base operations, 6 batch scopes, 18 magic idioms and the row counts; emits `data-op`, `data-path`, `data-test` and `data-status` for every row. It also parses the browser methods and Rust functions by scope, so the headline counts are not hand-written. |
| `build_page.py` | Renders the page; inserts every generated table and the checked `<div id="surface-counts">`. |
| `page_body.html` | Prose and section structure, with `{{...}}` row and count markers. |
| `page.css` | The inline aegis-ink stylesheet, including the fonts. |
| `probe_25.py` | Runs every 2.5 manager operation on a temporary synthetic file. |
| `probe_inherited.py` | Runs the nine inherited operations, the six batch scopes and the magic idioms. |
| `probe_30.py` | Runs every present 3.0 Python manager operation. |
| `probe_files.py` | Drives the 2.5/3.0 file matrix: application_id, user_version, 1.x migration, sketch move-aside, encrypted dict, sanitized consumer fixture and sync idioms. |
| `probe_errors.py` | Compares observed returns and errors, including atomicity of all six `load` operations. |
| `probe_exports.py` | Compares installed 2.5, main 2.5 and the 3.0 wheel exports and `import *`. |
| `probe_wal.py` | A separate live writer, a committed hot WAL, 2.5 read-only and writable opens, snapshots, a post-checkpoint control and a fresh schema-in-WAL case. Records Python/SQLite/aiosqlite/beaver versions. |
| `mutation_test.py` | Copies the tree, proves the clean page check passes, then deletes `AsyncBeaverBase.on` and adds a base method; both must fail. The working tree is never edited. |
| `run_evidence.sh` | Re-runs every lane and writes sanitized files to `evidence/`. `set -euo pipefail`; the export lane is the one explicitly allowed red. |

## Reproduce

```bash
# manifest, page rows and the drift self-test
make contract-check

# all lanes; PY25 and PY30 are interpreters with 2.5 and the 3.0 wheel;
# PY25_OVERLAY is the directory with the uv.lock FastAPI/Starlette pair
PY25=... PY30=... PY25_OVERLAY=... CHROMIUM=... bash plans/contract/run_evidence.sh
```

`make contract-check` runs the row check and the mutation self-test. The
evidence files are sanitized: `<worktree>`, `<PY25>`, `<PY30>`, `<target>` and
`<temp>` replace machine paths. No downstream checkout, user database or
credential is committed.

## Locked baseline

`tests/unit` is green on the pair pinned by `uv.lock`: FastAPI 0.120.4 and
Starlette 0.49.3, 376 passed. An independent newer environment (FastAPI
0.165.0 / Starlette 1.10.0) produces five failures because the tests assert on
the private `app.routes` shape; `app.openapi()` still reports the same routes.
The dependency ceiling and the route assertions are implementation backlog, not
contract evidence. The two Python coverage lanes are below 100% (2.5: 88%, 3.0:
96%). Browser and whole-port coverage were not run. See sections 12 and 15 of
the page.
