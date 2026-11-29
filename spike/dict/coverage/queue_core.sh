#!/usr/bin/env bash
# Build native and Node WASM profiles and enforce exact eleven-module coverage.
set -euo pipefail
cd "$(dirname "$0")/.."
: "${CARGO_TARGET_DIR:?set a reusable build directory}"
: "${LIST_COVERAGE_DIR:?set a fresh output directory}"
: "${BEAVER_REFERENCE_PYTHON:?set Python from the installed Beaver 2.5 reference}"
output=$(realpath -m "$LIST_COVERAGE_DIR")
mkdir -p "$output"
if [ -e "$output/native-lane" ] || [ -e "$output/wasm-lane" ]; then
    echo "output directory is not fresh: $output" >&2
    exit 2
fi
llvm="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin"

LIST_COVERAGE_DIR="$output/native-lane" bash coverage/native_core.sh
LIST_COVERAGE_DIR="$output/wasm-lane" bash coverage/wasm_core.sh
mapfile -t sources < <(PYTHONPATH=coverage python3 -c 'import whole_core; print(*sorted(whole_core.QUEUE_SOURCES), sep="\n")')
python3 coverage/core_manifest.py "$output" \
    --sources "${sources[@]}" --native "$output/native-lane" --wasm "$output/wasm-lane" > "$output/manifest.json"
python3 coverage/whole_core.py "$output/manifest.json" "$output/check" \
    --llvm-cov "$llvm/llvm-cov" --lanes native wasm-probe \
    --sources "${sources[@]}" --expect-lines 2146 --expect-branches 332
