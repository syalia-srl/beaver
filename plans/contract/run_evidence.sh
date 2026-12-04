#!/usr/bin/env bash
# Re-run every lane the release contract cites and write sanitized evidence.
# Required: PY25 (beaver 2.5 interpreter), PY30 (3.0 wheel interpreter),
# CHROMIUM (a Chromium binary Playwright can launch).
#
# PY30 is the candidate wheel only. It must not have beaver-db 2.5 installed:
# every released 2.5 side runs in PY25, in a separate process. Mixing both in
# one interpreter lets the candidate stand in for the oracle.
#
# Optional: PY25_OVERLAY is a directory with the FastAPI/Starlette pair pinned
# by uv.lock (0.120.4 / 0.49.3). Without it the 2.5 unit lane uses whatever is
# installed, which may be the newer pair that produces the five known failures.
# When it is set, the loaded pair is measured and must equal the lock file.
#
# Optional: PY30_WHEEL is the wheel file installed in PY30. It is hashed into
# the head-wheel provenance. For the differential lane, PY30 must also have
# beaver-db 2.5 importable; the CI wheel environment installs both.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
EVID="$ROOT/plans/contract/evidence"
mkdir -p "$EVID"
# A skipped page/mutation check must not leave the previous commit's verdicts
# in the uploaded artifact as if this run produced them.
rm -f "$EVID/contract_check.txt" "$EVID/mutation.txt"
: "${PY25:?set PY25 to a Python with beaver 2.5 installed}"
: "${PY30:?set PY30 to a Python with the 3.0 wheel installed}"
TARGET=${CARGO_TARGET_DIR:-$ROOT/.cargo-target}
CARGO_SUMMARY="$ROOT/plans/contract/cargo_summary.py"
PY25_OVERLAY=${PY25_OVERLAY:-}
NEUTRAL=$(mktemp -d)
trap 'rm -rf "$NEUTRAL"' EXIT

sanitize() {
  sed -e "s#${PY25}#<PY25>#g" \
      -e "s#${PY30}#<PY30>#g" \
      -E -e "s#[^\" ]*/lib/python3\.[0-9]+/site-packages#<SITE>/lib/python/site-packages#g" \
      -e "s#${ROOT}#<worktree>#g" \
      -e "s#${TARGET}#<target>#g" \
      -e "s#/tmp/beaver-[A-Za-z0-9._-]+#<temp>#g" \
      -e $'s/\x1b\\[[0-9;]*[A-Za-z]//g' \
      -e '/^ *(Updating|Downloading|Downloaded) /d'
}

echo "== interpreter identity"
( cd "$NEUTRAL" && "$PY25" -c '
import importlib.metadata as m, pathlib, beaver
assert m.version("beaver-db") == "2.5.0", m.version("beaver-db")
location = pathlib.Path(beaver.__file__).resolve()
assert "site-packages" in location.parts, location
print("PY25 beaver-db", m.version("beaver-db"), location)
' ) | sanitize | tee "$EVID/interpreter_identity.txt"
( cd "$NEUTRAL" && "$PY30" -c '
import importlib.metadata as m, pathlib, beaver
version = m.version("beaver-db")
assert version != "2.5.0", version
location = pathlib.Path(beaver.__file__).resolve()
assert "site-packages" in location.parts, location
assert "beaver_spike" not in location.parts, location
print("PY30 beaver-db", version, location)
' ) | sanitize | tee -a "$EVID/interpreter_identity.txt"

# Append the summary derived from the individual `test result:` lines. The
# checker refuses a log that already carries a summary, edits the totals or
# drops a suite, so the page cannot quote a hand-written number.
summarize_lib() {
  local file=$1
  python3 "$CARGO_SUMMARY" --append "$file" \
    --expect-suites 1 --expect-passed 518 --expect-ignored 1
}

summarize_tests() {
  local file=$1
  python3 "$CARGO_SUMMARY" --append "$file" --tests \
    --expect-suites 24 --expect-passed 722 --expect-ignored 26 \
    --library-suites 1 --library-passed 518 --library-ignored 1
}

summarize_reference() {
  local file=$1
  python3 "$CARGO_SUMMARY" --append "$file" \
    --expect-suites 7 --expect-passed 14 --expect-ignored 0
}

echo "== export gate self-test"
python3 "$ROOT/plans/contract/check_exports.py" --self-test \
  | tee "$EVID/export_gate_self_test.txt"

echo "== manifest counts"
python3 "$ROOT/plans/contract/inventory.py" | tee "$EVID/counts.txt"
python3 "$CARGO_SUMMARY" --self-test | tee "$EVID/cargo_summary_self_test.txt"

echo "== operation probes"
"$PY25" "$ROOT/plans/contract/probe_25.py" --json "$EVID/probe_25.json" \
  | tee "$EVID/probe_25.txt"
"$PY25" "$ROOT/plans/contract/probe_inherited.py" \
  --json "$EVID/probe_inherited.json" | tee "$EVID/probe_inherited.txt"
"$PY30" "$ROOT/plans/contract/probe_30.py" --json "$EVID/probe_30.json" \
  | tee "$EVID/probe_30.txt"
"$PY30" "$ROOT/plans/contract/probe_lifecycle_surface.py" \
  --json "$EVID/lifecycle_surface_wheel.json" \
  | tee "$EVID/lifecycle_surface_wheel.txt"
"$PY25" "$ROOT/plans/contract/probe_wal.py" --json "$EVID/probe_wal.json" \
  | tee "$EVID/probe_wal.txt"

echo "== legacy sketch count: installed 2.5 versus the 3.0 wheel (read-only)"
python3 "$ROOT/plans/contract/probe_legacy_count.py" \
  --py25 "$PY25" --py30 "$PY30" --db "$NEUTRAL/legacy-count.db" \
  | tee "$EVID/legacy_count.txt"

echo "== automatic mutation-event oracle"
"$PY25" "$ROOT/plans/contract/probe_auto_events.py" --impl 25 \
  --json "$EVID/probe_auto_events_25.json" \
  | sanitize | tee "$EVID/probe_auto_events_25.txt"
"$PY30" "$ROOT/plans/contract/probe_auto_events.py" --impl 30 \
  --json "$EVID/probe_auto_events_30.json" \
  | sanitize | tee "$EVID/probe_auto_events_30.txt"
python3 "$ROOT/plans/contract/compare_auto_events.py" \
  --reference "$EVID/probe_auto_events_25.json" \
  --wheel "$EVID/probe_auto_events_30.json" \
  --out "$EVID/auto_events.txt"
cat "$EVID/auto_events.txt"

# Route enumeration, not execution: app.openapi() only, 0 HTTP requests.
echo "== route enumeration on 2.5 main and installed 2.5.0 (no HTTP requests)"
PYTHONPATH="$ROOT${PYTHONPATH:+:$PYTHONPATH}" \
  "$PY25" "$ROOT/plans/contract/probe_routes.py" \
  --expected-operations 33 --expected-paths 29 \
  --inventory "$ROOT/plans/contract/inventory.py" \
  --json "$EVID/probe_routes_main.json" | sanitize | tee "$EVID/probe_routes_main.txt"
( cd "$NEUTRAL" && env -u PYTHONPATH "$PY25" "$ROOT/plans/contract/probe_routes.py" \
    --expected-operations 29 --expected-paths 25 \
    --json "$EVID/probe_routes_installed.json" ) \
  | sanitize | tee "$EVID/probe_routes_installed.txt"

echo "== file and shape probes"
PY25="$PY25" PY30="$PY30" python3 "$ROOT/plans/contract/probe_files.py" \
  --json "$EVID/probe_files.json" | sanitize | tee "$EVID/probe_files.txt"
PY25="$PY25" PY30="$PY30" python3 "$ROOT/plans/contract/probe_errors.py" \
  --json "$EVID/probe_errors.json" | sanitize | tee "$EVID/probe_errors.txt"

# Require a fresh, complete, passing export result.
echo "== export probe"
rm -f "$EVID/probe_exports.json"
export_started=$(date +%s)
set +e
PY25="$PY25" PY30="$PY30" python3 "$ROOT/plans/contract/probe_exports.py" \
  --json "$EVID/probe_exports.json" | sanitize | tee "$EVID/probe_exports.txt"
export_rc=${PIPESTATUS[0]}
set -e
echo "export_exit=$export_rc" | tee -a "$EVID/probe_exports.txt"
python3 "$ROOT/plans/contract/check_exports.py" \
  --json "$EVID/probe_exports.json" --rc "$export_rc" --since "$export_started" \
  | tee "$EVID/export_gate.txt"

echo "== 2.5 unit suite and coverage (locked pair when PY25_OVERLAY is set)"
read -r LOCK_FASTAPI LOCK_STARLETTE <<<"$(python3 - "$ROOT/uv.lock" <<'PY'
import re
import sys

text = open(sys.argv[1]).read()
def version(name):
    match = re.search(r'^name = "%s"\nversion = "([^"]+)"' % name, text, re.M)
    if not match:
        raise SystemExit(f"{name} is not pinned in uv.lock")
    return match.group(1)
print(version("fastapi"), version("starlette"))
PY
)"
if [ -z "$LOCK_FASTAPI" ] || [ -z "$LOCK_STARLETTE" ]; then
  echo "could not read the FastAPI/Starlette pair from uv.lock" >&2
  exit 1
fi
if [ -n "$PY25_OVERLAY" ]; then
  HAVE_PAIR=$(
    PYTHONPATH="$PY25_OVERLAY" "$PY25" -c \
      'import importlib.metadata as m; print(m.version("fastapi"), m.version("starlette"))'
  )
else
  HAVE_PAIR=$(
    env -u PYTHONPATH "$PY25" -c \
      'import importlib.metadata as m; print(m.version("fastapi"), m.version("starlette"))'
  )
fi
read -r HAVE_FASTAPI HAVE_STARLETTE <<<"$HAVE_PAIR"
{
  "$PY25" -c 'import importlib.metadata as m; print("beaver-db==" + m.version("beaver-db"))'
  echo "fastapi==$HAVE_FASTAPI"
  echo "starlette==$HAVE_STARLETTE"
  "$PY25" -c 'import importlib.metadata as m; print("aiosqlite==" + m.version("aiosqlite"))'
  "$PY25" -c 'import importlib.metadata as m; print("pytest==" + m.version("pytest"))'
  echo "uv.lock: fastapi==$LOCK_FASTAPI starlette==$LOCK_STARLETTE"
} | sanitize | tee "$EVID/pytest25-versions.txt"
if [ -n "$PY25_OVERLAY" ] && { [ "$HAVE_FASTAPI" != "$LOCK_FASTAPI" ] || [ "$HAVE_STARLETTE" != "$LOCK_STARLETTE" ]; }; then
  echo "PY25_OVERLAY loads FastAPI $HAVE_FASTAPI / Starlette $HAVE_STARLETTE, not the uv.lock pair $LOCK_FASTAPI / $LOCK_STARLETTE" >&2
  exit 1
fi
( cd "$ROOT" && PYTHONPATH="${PY25_OVERLAY}${PYTHONPATH:+:$PYTHONPATH}" \
    "$PY25" -m pytest tests/unit -q --cov=beaver --cov-report=term ) \
  2>&1 | sanitize | tee "$EVID/pytest25.txt"

echo "== head-wheel provenance"
{
  echo "head=$(git -C "$ROOT" rev-parse HEAD)"
  echo "run=${GITHUB_RUN_ID:-local}"
  echo "job=${GITHUB_JOB:-local}"
  ( cd "$NEUTRAL" && "$PY30" -c 'import importlib.metadata as m, pathlib, beaver; d=m.distribution("beaver-db"); print("package=" + d.metadata["Name"]); print("version=" + d.version); print("module=" + str(pathlib.Path(beaver.__file__).resolve()))' )
  if [ -n "${PY30_WHEEL:-}" ]; then
    echo "wheel=$(basename "$PY30_WHEEL")"
    echo "sha256=$(sha256sum "$PY30_WHEEL" | cut -d' ' -f1)"
    python3 "$ROOT/plans/contract/wheel_payload.py" "$PY30_WHEEL" \
      --out "$EVID/wheel_payload.txt"
  fi
} | sanitize | tee "$EVID/head_wheel_provenance.txt"
if [ -n "${PY30_WHEEL:-}" ]; then
  cp "$EVID/wheel_payload.txt" "$EVID/wheel_provenance_payload.txt"
fi

echo "== 3.0 Python adapter suite and coverage"
( cd "$ROOT/spike/dict" && REFERENCE_PYTHON="$PY25" BEAVER_25_PYTHON="$PY25" \
    "$PY30" -m pytest -q -o asyncio_mode=auto \
    tests/test_python_*.py tests/test_native_runtime.py \
    --cov=beaver --cov-report=term ) 2>&1 | sanitize | tee "$EVID/pytest30.txt"
echo "== 3.0 full wheel suite"
( cd "$ROOT/spike/dict" && REFERENCE_PYTHON="$PY25" BEAVER_25_PYTHON="$PY25" \
    "$PY30" -m pytest -q tests/test_*.py ) 2>&1 | sanitize | tee "$EVID/pytest30_full.txt"
count_pytest() {
  python3 - "$1" <<'PY'
import re
import sys
text = open(sys.argv[1]).read()
passed = re.search(r"(\d+) passed", text)
skipped = re.search(r"(\d+) skipped", text)
print(passed.group(1) if passed else 0, skipped.group(1) if skipped else 0)
PY
}
read -r SELECTED_PASSED SELECTED_SKIPPED <<<"$(count_pytest "$EVID/pytest30.txt")"
read -r FULL_PASSED FULL_SKIPPED <<<"$(count_pytest "$EVID/pytest30_full.txt")"
{
  echo "selected_passed=$SELECTED_PASSED"
  echo "selected_skipped=$SELECTED_SKIPPED"
  echo "full_passed=$FULL_PASSED"
  echo "full_skipped=$FULL_SKIPPED"
} | tee -a "$EVID/head_wheel_provenance.txt"

echo "== evidence source identity"
{
  echo "head=$(git -C "$ROOT" rev-parse HEAD)"
  echo "run=${GITHUB_RUN_ID:-local}"
  echo "job=${GITHUB_JOB:-local}"
  echo "server=${GITHUB_SERVER_URL:-https://github.com}"
  echo "repository=${GITHUB_REPOSITORY:-syalia-srl/beaver}"
  echo "measured_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "selected_passed=$SELECTED_PASSED"
  echo "selected_skipped=$SELECTED_SKIPPED"
  echo "full_passed=$FULL_PASSED"
  echo "full_skipped=$FULL_SKIPPED"
} | tee "$EVID/run_identity.txt"

echo "== 3.0 automatic mutation-event suites"
( cd "$ROOT/spike/dict" && REFERENCE_PYTHON="$PY25" BEAVER_25_PYTHON="$PY25" \
    "$PY30" -m pytest -q -o asyncio_mode=auto \
    tests/test_auto_events.py tests/test_auto_events_typed.py \
    tests/test_auto_events_differential.py ) \
  2>&1 | sanitize | tee "$EVID/pytest30_auto_events.txt"

echo "== Rust library, integration and reference suites"
( cd "$ROOT/spike/dict" && CARGO_TARGET_DIR="$TARGET" \
    timeout --kill-after=30s 900 cargo test --release --locked --lib ) \
  2>&1 | sanitize > "$EVID/cargo_lib.txt"
summarize_lib "$EVID/cargo_lib.txt"
# One test thread keeps the log readable. Child fixtures still print their own
# result lines inside the parent block; cargo_summary.py takes only the last
# result in each top-level Running block, so those child lines are not suites.
( cd "$ROOT/spike/dict" && CARGO_TARGET_DIR="$TARGET" \
    timeout --kill-after=30s 1200 cargo test --release --locked --tests -- --test-threads=1 ) \
  2>&1 | sanitize > "$EVID/cargo_tests.txt"
summarize_tests "$EVID/cargo_tests.txt"
REFERENCE_VERSION=$(
  "$PY25" -c 'import importlib.metadata as m; print(m.version("beaver-db"))'
)
if [ "$REFERENCE_VERSION" != "2.5.0" ]; then
  echo "PY25 reports beaver-db $REFERENCE_VERSION, not the released 2.5.0" >&2
  exit 1
fi
( cd "$ROOT/spike/dict" && CARGO_TARGET_DIR="$TARGET" \
    BEAVER_REFERENCE_PYTHON="$PY25" REFERENCE_PYTHON="$PY25" \
    cargo test --release --locked --test engine --test list --test queue --test log --test graph --test lock --test events -- --ignored ) \
  2>&1 | sanitize > "$EVID/cargo_reference.txt"
summarize_reference "$EVID/cargo_reference.txt"

echo "== browser probes"
( cd "$ROOT/spike/dict" && for probe in browser list_browser queue_client_browser \
    sketch_browser vectors_browser batched_browser log_browser blob_browser docs_browser; do
    echo "--- $probe"
    CHROMIUM="$CHROMIUM" "$PY25" "tests/$probe.py" 2>&1 | grep -vE '^127\.0\.0\.1 '
  done ) | sanitize | tee "$EVID/browser.txt"

if [ "${SKIP_EVIDENCE_PAGE_CHECK:-0}" != "1" ]; then
  echo "== page check against the regenerated evidence"
  python3 "$ROOT/plans/contract/inventory.py" \
    --check-html "$ROOT/plans/2026-11-30-beaver-3.0-contract-inventory.html" \
    | tee "$EVID/contract_check.txt"
  python3 "$ROOT/plans/contract/mutation_test.py" | tee "$EVID/mutation.txt"
else
  echo "== page check skipped (regeneration lane)"
fi
echo "evidence written under plans/contract/evidence (export lane green)"
