#!/usr/bin/env bash
# Re-run every lane the release contract cites and write sanitized evidence.
# Required: PY25 (beaver 2.5 interpreter), PY30 (3.0 wheel interpreter),
# CHROMIUM (a Chromium binary Playwright can launch).
#
# Optional: PY25_OVERLAY is a directory with the FastAPI/Starlette pair pinned
# by uv.lock (0.120.4 / 0.49.3). Without it the 2.5 unit lane uses whatever is
# installed, which may be the newer pair that produces the five known failures.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
EVID="$ROOT/plans/contract/evidence"
mkdir -p "$EVID"
: "${PY25:?set PY25 to a Python with beaver 2.5 installed}"
: "${PY30:?set PY30 to a Python with the 3.0 wheel installed}"
TARGET=${CARGO_TARGET_DIR:-$ROOT/.cargo-target}
PY25_OVERLAY=${PY25_OVERLAY:-}

sanitize() {
  sed -e "s#${PY25}#<PY25>#g" \
      -e "s#${PY30}#<PY30>#g" \
      -E -e "s#[^ ]*/lib/python3\.[0-9]+/site-packages#<SITE>/lib/python/site-packages#g" \
      -e "s#${ROOT}#<worktree>#g" \
      -e "s#${TARGET}#<target>#g" \
      -e "s#/tmp/beaver-[A-Za-z0-9._-]+#<temp>#g"
}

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

echo "== file, shape and export probes"
PY25="$PY25" PY30="$PY30" python3 "$ROOT/plans/contract/probe_files.py" \
  --json "$EVID/probe_files.json" | sanitize | tee "$EVID/probe_files.txt"
PY25="$PY25" PY30="$PY30" python3 "$ROOT/plans/contract/probe_errors.py" \
  --json "$EVID/probe_errors.json" | sanitize | tee "$EVID/probe_errors.txt"

# The export probe is intentionally red until C12 is fixed. Its non-zero exit
# is the only allowed red lane; every other command is guarded by `set -e`.
echo "== export probe (expected red: C12 / B3-E22)"
set +e
PY25="$PY25" PY30="$PY30" python3 "$ROOT/plans/contract/probe_exports.py" \
  --json "$EVID/probe_exports.json" | sanitize | tee "$EVID/probe_exports.txt"
export_rc=${PIPESTATUS[0]}
set -e
echo "export_exit=$export_rc (expected 1 until C12 is fixed)" | tee -a "$EVID/probe_exports.txt"

echo "== 2.5 unit suite and coverage (locked pair when PY25_OVERLAY is set)"
( cd "$ROOT" && PYTHONPATH="${PY25_OVERLAY}${PYTHONPATH:+:$PYTHONPATH}" \
    "$PY25" -m pytest tests/unit -q --cov=beaver --cov-report=term ) \
  2>&1 | sanitize | tee "$EVID/pytest25.txt"

echo "== 3.0 Python adapter suite and coverage"
( cd "$ROOT/spike/dict" && "$PY30" -m pytest -q -o asyncio_mode=auto \
    tests/test_python_*.py tests/test_native_runtime.py \
    --cov=beaver_spike --cov-report=term ) 2>&1 | sanitize | tee "$EVID/pytest30.txt"

echo "== Rust library, integration and reference suites"
( cd "$ROOT/spike/dict" && CARGO_TARGET_DIR="$TARGET" cargo test --locked --lib ) \
  2>&1 | sanitize | tee "$EVID/cargo_lib.txt"
( cd "$ROOT/spike/dict" && CARGO_TARGET_DIR="$TARGET" cargo test --locked --tests ) \
  2>&1 | sanitize > "$EVID/cargo_tests.txt"
awk '/^test result: ok\./ {p+=$4; f+=$6; i+=$8; n++} END {printf "%d suites, %d passed, %d failed, %d ignored\n", n,p,f,i}' \
  "$EVID/cargo_tests.txt" | tee -a "$EVID/cargo_tests.txt"
( cd "$ROOT/spike/dict" && CARGO_TARGET_DIR="$TARGET" \
    BEAVER_REFERENCE_PYTHON="$PY25" REFERENCE_PYTHON="$PY25" \
    cargo test --locked --test engine --test list --test queue --test log -- --ignored ) \
  2>&1 | sanitize > "$EVID/cargo_reference.txt"
awk '/^test result: ok\./ {p+=$4; f+=$6; i+=$8; n++} END {printf "%d suites, %d passed, %d failed, %d ignored\n", n,p,f,i}' \
  "$EVID/cargo_reference.txt" | tee -a "$EVID/cargo_reference.txt"

echo "== browser probes"
( cd "$ROOT/spike/dict" && for probe in browser list_browser queue_client_browser \
    sketch_browser vectors_browser batched_browser log_browser blob_browser docs_browser; do
    echo "--- $probe"
    CHROMIUM="$CHROMIUM" "$PY25" "tests/$probe.py" 2>&1 | grep -vE '^127\.0\.0\.1 '
  done ) | sanitize | tee "$EVID/browser.txt"

if [ "$export_rc" -ne 0 ] && [ "$export_rc" -ne 1 ]; then
  echo "the export probe exited $export_rc, not the expected 1 (C12 open) or 0 (C12 fixed)" >&2
  exit 1
fi
if [ "$export_rc" -eq 1 ]; then
  echo "evidence written under plans/contract/evidence (export lane red: C12 open)"
else
  echo "evidence written under plans/contract/evidence (export lane green: C12 fixed)"
fi
