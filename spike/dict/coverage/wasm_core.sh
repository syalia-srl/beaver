#!/usr/bin/env bash
# Build a Rust-only WASM probe and run it in a Node worker.
set -euo pipefail
cd "$(dirname "$0")/.."
: "${CARGO_TARGET_DIR:?set a reusable build directory}"
: "${LIST_COVERAGE_DIR:?set an output directory}"
: "${WASM_BINDGEN:=wasm-bindgen}"
mkdir -p "$LIST_COVERAGE_DIR"
output=$(realpath "$LIST_COVERAGE_DIR")
llvm="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin"

# Keep the LLVM counter symbols without installing a filesystem profile writer.
printf 'int __llvm_profile_runtime;\n' > "$output/runtime.c"
"${CC_wasm32_unknown_unknown:-clang}" --target=wasm32-unknown-unknown \
    -c "$output/runtime.c" -o "$output/runtime.o"
# The workspace wrapper adds the runtime stub to every instrumented link,
# including the cdylib the example is built beside.
export BEAVER_PROFILE_RUNTIME="$output/runtime.o"
RUSTC_BOOTSTRAP=1 RUSTC_WORKSPACE_WRAPPER="$PWD/coverage/wasm_rustc.sh" \
    cargo rustc --locked --target wasm32-unknown-unknown --example list_coverage_wasm -- \
    -C link-arg=--emit-relocs
cp "$CARGO_TARGET_DIR/wasm32-unknown-unknown/debug/examples/list_coverage_wasm.wasm" "$output/coverage.wasm"

python3 coverage/wasm_profile.py prepare "$output/coverage.wasm" "$output/layout.json" \
    --objdump "$llvm/llvm-objdump"
python3 coverage/wasm_profile.py prune "$output/coverage.wasm" --layout "$output/layout.json"
"$WASM_BINDGEN" --target web --out-name probe --out-dir "$output" "$output/coverage.wasm"
mv "$output/probe.js" "$output/probe.mjs"
node_args=()
if [[ ${BEAVER_WASM_LOW_MEMORY:-0} == 1 ]]; then
    # Use V8's baseline WASM compiler on memory-constrained coverage workers.
    node_args=(--v8-pool-size=1 --max-old-space-size=64 --wasm-num-compilation-tasks=1 --liftoff-only)
fi
node "${node_args[@]}" coverage/wasm_worker.mjs "$output/probe.mjs" "$output/probe_bg.wasm" "$output/layout.json" \
    > "$output/counters.json"
python3 coverage/wasm_profile.py report "$output/layout.json" "$output/counters.json" "$output/worker.txt"
"$llvm/llvm-profdata" merge "$output/worker.txt" -o "$output/wasm.profdata"
"$llvm/llvm-cov" export -format=lcov "$output/coverage.wasm" \
    -instr-profile="$output/wasm.profdata" src/*.rs > "$output/wasm.lcov"
"$llvm/llvm-cov" export "$output/coverage.wasm" \
    -instr-profile="$output/wasm.profdata" src/*.rs > "$output/wasm.json"
