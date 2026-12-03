#!/usr/bin/env bash
# Build native and Node WASM profiles and enforce exact shared-core coverage.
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
python3 coverage/core_manifest.py "$output" \
    --native "$output/native-lane" --wasm "$output/wasm-lane" > "$output/manifest.json"
gate_status=0
python3 coverage/whole_core.py "$output/manifest.json" "$output/check" \
    --llvm-cov "$llvm/llvm-cov" --lanes native wasm-probe \
    --expect-lines 10349 --expect-branches 1566 || gate_status=1
python3 coverage/sql_core.py "$output/native-lane" \
    --llvm-cov "$llvm/llvm-cov" \
    --json "$output/sql.json" || gate_status=1
python3 coverage/migrate_core.py "$output/native-lane" \
    --llvm-cov "$llvm/llvm-cov" \
    --expect-lines 1044 --total-lines 1097 --expect-branches 139 --total-branches 176 \
    --json "$output/migrate.json" || gate_status=1
python3 coverage/migrate_core.py "$output/native-lane" --source backup \
    --llvm-cov "$llvm/llvm-cov" \
    --expect-lines 247 --total-lines 262 --expect-branches 25 --total-branches 30 \
    --json "$output/backup.json" || gate_status=1
python3 coverage/write_channel_coverage.py "$output" \
    --out "$output/channel_coverage.txt" \
    --head "$(git rev-parse HEAD)" \
    --run "${GITHUB_RUN_ID:-local}" \
    --job "${GITHUB_JOB:-local}" \
    --server "${GITHUB_SERVER_URL:-https://github.com}" \
    --repository "${GITHUB_REPOSITORY:-syalia-srl/beaver}" \
    --measured-at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
    --migrate "$output/migrate.json" --backup "$output/backup.json" \
    --rust-version "$(rustc --version), $("$llvm/llvm-cov" --version | head -1)"
exit "$gate_status"
