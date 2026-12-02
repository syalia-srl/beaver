#!/usr/bin/env bash
# Run native Rust coverage, including the installed-release exchanges.
set -euo pipefail
cd "$(dirname "$0")/.."
: "${CARGO_TARGET_DIR:?set a reusable build directory}"
: "${LIST_COVERAGE_DIR:?set a fresh output directory}"
: "${BEAVER_REFERENCE_PYTHON:?set Python from the installed Beaver 2.5 reference}"
mkdir -p "$LIST_COVERAGE_DIR"
output=$(realpath "$LIST_COVERAGE_DIR")
mkdir "$output/native"
export LLVM_PROFILE_FILE="$output/native/%m-%p.profraw"
export REFERENCE_PYTHON="$BEAVER_REFERENCE_PYTHON"
export RUSTC_BOOTSTRAP=1 RUSTFLAGS="-C instrument-coverage -Z coverage-options=branch"
llvm="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin"

cargo test --locked --no-run --message-format=json > "$output/native-artifacts.jsonl"
cargo test --locked
cargo test --locked --test list installed_beaver_25_lists_exchange_both_directions -- --ignored
cargo test --locked --test queue installed_25_queue_files_both_directions -- --ignored
cargo test --locked --test readonly a_real_2_5_archive_reads_its_sketch_read_only -- --ignored
cargo test --locked --test log -- --ignored
cargo test --locked --test engine released_25_encryption_and_dump_exchange -- --ignored
cargo test --locked --test graph -- --ignored
cargo test --locked --test channel -- --ignored
cargo test --locked --test events -- --ignored
cargo test --locked --test lock -- --ignored

mapfile -t binaries < <(jq -r 'select(.reason=="compiler-artifact" and .profile.test and
    .executable != null) | .executable' "$output/native-artifacts.jsonl")
objects=("${binaries[0]}")
for binary in "${binaries[@]:1}"; do objects+=(-object "$binary"); done
"$llvm/llvm-profdata" merge -sparse "$output"/native/*.profraw -o "$output/native.profdata"
"$llvm/llvm-cov" export -num-threads=1 -format=lcov "${objects[@]}" \
    -instr-profile="$output/native.profdata" src/*.rs > "$output/native.lcov"
"$llvm/llvm-cov" export -num-threads=1 -skip-functions "${objects[@]}" \
    -instr-profile="$output/native.profdata" src/*.rs > "$output/native.json"
