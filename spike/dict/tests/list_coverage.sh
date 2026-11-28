# Build and measure the list and dictionary worker clients.
set -euo pipefail
cd "$(dirname "$0")/.."

: "${CARGO_TARGET_DIR:?set a reusable Wasm target directory}"
: "${LIST_COVERAGE_DIR:?set a dedicated coverage output directory}"
: "${LIST_PYTHON:=python3}"
: "${WASM_BINDGEN:=wasm-bindgen}"

mkdir -p "$LIST_COVERAGE_DIR"
profile=$(realpath "$LIST_COVERAGE_DIR")
llvm="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin"
wasm="$CARGO_TARGET_DIR/wasm32-unknown-unknown/debug/beaver_dict.wasm"

# The browser reads the LLVM counters from linear memory. The stub satisfies
# LLVM's link-time runtime symbol without pulling in a host profile writer.
printf 'int __llvm_profile_runtime;\n' > "$profile/runtime.c"
"${CC_wasm32_unknown_unknown:-clang}" --target=wasm32-unknown-unknown \
  -c "$profile/runtime.c" -o "$profile/runtime.o"
RUSTC_BOOTSTRAP=1 cargo rustc --locked --target wasm32-unknown-unknown --lib -- \
  -C debuginfo=1 -C instrument-coverage -Z no-profiler-runtime -Z coverage-options=branch \
  -C link-arg=--emit-relocs -C "link-arg=$profile/runtime.o"
cp "$wasm" "$profile/coverage.wasm"
"$LIST_PYTHON" tests/list_wasm_coverage.py prepare "$profile/coverage.wasm" "$profile/layout.json" \
  --objdump "$llvm/llvm-objdump"
"$WASM_BINDGEN" --target web --out-name beaver_dict --out-dir web/pkg "$profile/coverage.wasm"
LIST_V8_PROFILE="$profile/v8.json" LIST_WASM_LAYOUT="$profile/layout.json" \
  LIST_WASM_COUNTERS="$profile/counters.json" "$LIST_PYTHON" tests/list_browser.py
"$LIST_PYTHON" tests/list_wasm_coverage.py report "$profile/layout.json" \
  "$profile/counters.json" "$profile/browser.txt"
"$llvm/llvm-profdata" merge "$profile/browser.txt" -o "$profile/browser.profdata"
"$llvm/llvm-cov" report "$profile/coverage.wasm" -instr-profile="$profile/browser.profdata" src/web.rs
"$llvm/llvm-cov" show "$profile/coverage.wasm" -instr-profile="$profile/browser.profdata" \
  --show-branches=count src/web.rs > "$profile/rust-lines.txt"
"$llvm/llvm-cov" export --format=lcov "$profile/coverage.wasm" \
  -instr-profile="$profile/browser.profdata" src/web.rs > "$profile/rust.lcov"
"$llvm/llvm-cov" export "$profile/coverage.wasm" \
  -instr-profile="$profile/browser.profdata" src/web.rs > "$profile/rust.json"
failed=0
"$LIST_PYTHON" tests/list_wasm_coverage.py lines "$profile/rust.lcov" || failed=1
"$LIST_PYTHON" tests/list_wasm_coverage.py regions "$profile/rust.json" || failed=1
NODE_PATH="$profile/node_modules${NODE_PATH:+:$NODE_PATH}" node tests/list_v8_coverage.cjs "$profile/v8.json" || failed=1
exit "$failed"
