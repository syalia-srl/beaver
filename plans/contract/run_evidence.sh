#!/usr/bin/env bash
# Re-run every lane the release contract cites and write sanitized evidence.
# Required: PY25 (beaver 2.5 interpreter), PY30 (3.0 wheel interpreter),
# CHROMIUM (a Chromium binary Playwright can launch).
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
: "${PY25:?set PY25 to a Python with beaver 2.5 installed}"
: "${PY30:?set PY30 to a Python with the 3.0 wheel installed}"
TARGET=${CARGO_TARGET_DIR:-$ROOT/.cargo-target}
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

# Append and verify a cargo summary line. The page quotes these numbers, so a
# changed suite count fails the lane instead of leaving the page unbacked.
summarize() {
  local file=$1 expected=$2
  awk '/^test result: ok\./ {p+=$4; f+=$6; i+=$8; n++} END {printf "%d suites, %d passed, %d failed, %d ignored\n", n,p,f,i}' \
    "$file" >> "$file"
  local actual
  actual=$(tail -1 "$file")
  if [ "$actual" != "$expected" ]; then
    echo "cargo summary mismatch in $file: '$actual', expected '$expected'" >&2
    exit 1
  fi
  echo "$actual"
}

echo "== export gate self-test"
python3 "$ROOT/plans/contract/check_exports.py" --self-test \
  | tee "$EVID/export_gate_self_test.txt"

echo "== manifest, page check and drift self-test"
python3 "$ROOT/plans/contract/inventory.py" | tee "$EVID/counts.txt"
python3 "$ROOT/plans/contract/inventory.py" \
  --check-html "$ROOT/plans/2026-11-30-beaver-3.0-contract-inventory.html" \
  | tee "$EVID/contract_check.txt"
python3 "$ROOT/plans/contract/mutation_test.py" | tee "$EVID/mutation.txt"

echo "== operation probes"
"$PY25" "$ROOT/plans/contract/probe_25.py" --json "$EVID/probe_25.json" \
  | tee "$EVID/probe_25.txt"
"$PY25" "$ROOT/plans/contract/probe_inherited.py" \
  --json "$EVID/probe_inherited.json" | tee "$EVID/probe_inherited.txt"
"$PY30" "$ROOT/plans/contract/probe_30.py" --json "$EVID/probe_30.json" \
  | tee "$EVID/probe_30.txt"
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

# The export probe is intentionally red until C12 is fixed. Its non-zero exit
# is the only allowed red lane; check_exports.py proves the JSON is fresh and
# complete and that the only failure is wheel_exports_three.
echo "== export probe (expected red: C12 / B3-E22 unless C12 is fixed)"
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
  "$PY30" -c 'import importlib.metadata as m; d=m.distribution("beaver_dict_spike"); print("package=" + d.metadata["Name"]); print("version=" + d.version)'
  if [ -n "${PY30_WHEEL:-}" ]; then
    echo "wheel=$(basename "$PY30_WHEEL")"
    echo "sha256=$(sha256sum "$PY30_WHEEL" | cut -d' ' -f1)"
  fi
} | sanitize | tee "$EVID/head_wheel_provenance.txt"

echo "== 3.0 Python adapter suite and coverage"
( cd "$ROOT/spike/dict" && "$PY30" -m pytest -q -o asyncio_mode=auto \
    tests/test_python_*.py tests/test_native_runtime.py \
    --cov=beaver_spike --cov-report=term ) 2>&1 | sanitize | tee "$EVID/pytest30.txt"

echo "== 3.0 automatic mutation-event suites"
( cd "$ROOT/spike/dict" && REFERENCE_PYTHON="$PY30" "$PY30" -m pytest -q \
    -o asyncio_mode=auto \
    tests/test_auto_events.py tests/test_auto_events_typed.py \
    tests/test_auto_events_differential.py ) \
  2>&1 | sanitize | tee "$EVID/pytest30_auto_events.txt"

echo "== Rust library, integration and reference suites"
( cd "$ROOT/spike/dict" && CARGO_TARGET_DIR="$TARGET" cargo test --release --locked --lib ) \
  2>&1 | sanitize > "$EVID/cargo_lib.txt"
summarize "$EVID/cargo_lib.txt" "1 suites, 449 passed, 0 failed, 1 ignored"
# One test thread keeps child worker summaries from interleaving with the
# parent suite's summary line.
( cd "$ROOT/spike/dict" && CARGO_TARGET_DIR="$TARGET" \
    cargo test --release --locked --tests -- --test-threads=1 ) \
  2>&1 | sanitize > "$EVID/cargo_tests.txt"
summarize "$EVID/cargo_tests.txt" "76 suites, 690 passed, 0 failed, 26 ignored"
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
summarize "$EVID/cargo_reference.txt" "7 suites, 14 passed, 0 failed, 0 ignored"

echo "== browser probes"
( cd "$ROOT/spike/dict" && for probe in browser list_browser queue_client_browser \
    sketch_browser vectors_browser batched_browser log_browser blob_browser docs_browser; do
    echo "--- $probe"
    CHROMIUM="$CHROMIUM" "$PY25" "tests/$probe.py" 2>&1 | grep -vE '^127\.0\.0\.1 '
  done ) | sanitize | tee "$EVID/browser.txt"

if [ "$export_rc" -eq 1 ]; then
  echo "evidence written under plans/contract/evidence (export lane red: C12 open)"
else
  echo "evidence written under plans/contract/evidence (export lane green: C12 fixed)"
fi
