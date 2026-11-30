#!/usr/bin/env bash
# Re-run every lane the release contract cites and write sanitized evidence.
# Required: PY25 (beaver 2.5 interpreter), PY30 (3.0 wheel interpreter),
# CHROMIUM (a Chromium binary Playwright can launch).
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
EVID="$ROOT/plans/contract/evidence"
mkdir -p "$EVID"
: "${PY25:?set PY25 to a Python with beaver 2.5 installed}"
: "${PY30:?set PY30 to a Python with the 3.0 wheel installed}"
TARGET=${CARGO_TARGET_DIR:-$ROOT/.cargo-target}

sanitize() {
  sed -e "s#${PY25}#<PY25>#g" \
      -e "s#${PY30}#<PY30>#g" \
      -e "s#${ROOT}-venv25#<PY25>#g" \
      -e "s#${ROOT}-venv30#<PY30>#g" \
      -e "s#beaver-3-inventory-venv25#<PY25>#g" \
      -e "s#beaver-3-inventory-venv30#<PY30>#g" \
      -e "s#${ROOT}#<worktree>#g" \
      -e "s#${TARGET}#<target>#g"
}

echo "== manifest and page check"
python3 "$ROOT/plans/contract/inventory.py" | tee "$EVID/counts.txt"
python3 "$ROOT/plans/contract/inventory.py" \
  --check-html "$ROOT/plans/2026-11-30-beaver-3.0-contract-inventory.html" \
  | tee "$EVID/contract_check.txt"

echo "== operation probes"
"$PY25" "$ROOT/plans/contract/probe_25.py" --json "$EVID/probe_25.json" \
  | tee "$EVID/probe_25.txt"
"$PY30" "$ROOT/plans/contract/probe_30.py" --json "$EVID/probe_30.json" \
  | tee "$EVID/probe_30.txt"

echo "== file, shape and export probes"
PY25="$PY25" PY30="$PY30" python3 "$ROOT/plans/contract/probe_files.py" \
  --json "$EVID/probe_files.json" | sanitize | tee "$EVID/probe_files.txt"
PY25="$PY25" PY30="$PY30" python3 "$ROOT/plans/contract/probe_errors.py" \
  --json "$EVID/probe_errors.json" | sanitize | tee "$EVID/probe_errors.txt"
PY25="$PY25" PY30="$PY30" python3 "$ROOT/plans/contract/probe_exports.py" \
  --json "$EVID/probe_exports.json" | sanitize | tee "$EVID/probe_exports.txt"

echo "== 2.5 unit suite and coverage"
( cd "$ROOT" && "$PY25" -m pytest tests/unit -q --cov=beaver --cov-report=term ) \
  2>&1 | sanitize | tee "$EVID/pytest25.txt"
echo "exit=$?" >> "$EVID/pytest25.txt"

echo "== 3.0 Python adapter suite and coverage"
( cd "$ROOT/spike/dict" && "$PY30" -m pytest -q -o asyncio_mode=auto \
    tests/test_python_*.py tests/test_native_runtime.py \
    --cov=beaver_spike --cov-report=term ) 2>&1 | sanitize | tee "$EVID/pytest30.txt"
echo "exit=$?" >> "$EVID/pytest30.txt"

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

echo "evidence written under plans/contract/evidence"
