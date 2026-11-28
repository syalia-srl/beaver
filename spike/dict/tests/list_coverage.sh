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
for suite in list pool queue; do
  case "$suite" in
    queue) script=queue_client_browser.py ;;
    *) script=${suite}_browser.py ;;
  esac
  LIST_V8_PROFILE="$profile/$suite-v8.json" LIST_WASM_LAYOUT="$profile/layout.json" \
    LIST_WASM_COUNTERS="$profile/$suite-counters.json" "$LIST_PYTHON" "tests/$script"
done
for capture in v8 counters; do
  jq -s 'add' "$profile/list-$capture.json" "$profile/pool-$capture.json" \
    "$profile/queue-$capture.json" > "$profile/$capture.json"
done
"$LIST_PYTHON" tests/list_wasm_coverage.py report "$profile/layout.json" \
  "$profile/counters.json" "$profile/browser.txt"
"$llvm/llvm-profdata" merge "$profile/browser.txt" -o "$profile/browser.profdata"
failed=0
for source in src/web.rs src/web/storage.rs; do
  name=$(basename "$source" .rs)
  "$llvm/llvm-cov" report "$profile/coverage.wasm" -instr-profile="$profile/browser.profdata" "$source"
  "$llvm/llvm-cov" export --format=lcov "$profile/coverage.wasm" \
    -instr-profile="$profile/browser.profdata" "$source" > "$profile/$name.lcov"
  "$llvm/llvm-cov" export "$profile/coverage.wasm" \
    -instr-profile="$profile/browser.profdata" "$source" > "$profile/$name.json"
  "$LIST_PYTHON" tests/list_wasm_coverage.py lines "$profile/$name.lcov" --source "$source" || failed=1
  "$LIST_PYTHON" tests/list_wasm_coverage.py regions "$profile/$name.json" --source "$source" || failed=1
done
NODE_PATH="$profile/node_modules${NODE_PATH:+:$NODE_PATH}" node tests/list_v8_coverage.cjs "$profile/v8.json" || failed=1
exit "$failed"
