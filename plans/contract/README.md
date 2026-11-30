# Beaver 3.0 release contract: checks and evidence

The page is `plans/2026-11-30-beaver-3.0-contract-inventory.html`. It is
generated from `page_body.html` and the AST manifest; do not hand-edit the rows.

## What each file is

| File | Purpose |
|---|---|
| `inventory.py` | AST manifest of the 2.5 public Python surface. Asserts 103 manager operations and the 383 stable IDs. |
| `build_page.py` | Renders the page; inserts every generated table. |
| `page_body.html` | Prose and section structure, with `{{...}}` row markers. |
| `page.css` | The inline aegis-ink stylesheet, including the fonts. |
| `probe_25.py` | Runs every 2.5 manager operation on a temporary synthetic file. |
| `probe_30.py` | Runs every present 3.0 Python manager operation. |
| `probe_files.py` | Drives the 2.5/3.0 file matrix: application_id, user_version, 1.x migration, sketch move-aside, encrypted dict, sanitized consumer fixture and sync idioms. |
| `probe_errors.py` | Compares observed returns and errors, including atomicity of all six `load` operations. |
| `probe_exports.py` | Compares installed 2.5, main 2.5 and the 3.0 wheel exports and `import *`. |
| `run_evidence.sh` | Re-runs every lane and writes sanitized files to `evidence/`. |

## Reproduce

```bash
# manifest and page rows
python3 plans/contract/inventory.py
python3 plans/contract/inventory.py --check-html \
  plans/2026-11-30-beaver-3.0-contract-inventory.html

# all lanes; PY25 and PY30 are interpreters with 2.5 and the 3.0 wheel
PY25=... PY30=... CHROMIUM=... bash plans/contract/run_evidence.sh
```

`make contract-check` runs the row check. The evidence files are sanitized:
`<worktree>`, `<PY25>`, `<PY30>` and `<target>` replace machine paths. No
downstream checkout, user database or credential is committed.

## Known red lanes

`tests/unit/test_server_routes.py` has five failures under the installed
FastAPI router shape; `app.openapi()` still reports 33 operations over 29
paths. The two Python coverage lanes are below 100% (2.5: 89%, 3.0: 96%).
Browser and whole-port coverage were not run. See sections 12 and 15 of the
page.
