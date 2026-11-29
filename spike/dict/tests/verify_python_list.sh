#!/usr/bin/env bash
# Build and verify the installed wheel with both coverage tools
set -euo pipefail
repo=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
run=$(realpath -m "${1:?Pass a new evidence directory}")
reference=$(realpath -s "${2:?Pass the Python executable with beaver-db 2.5.0 installed}")
tool_root=${BEAVER_PYTHON_TOOLS:-/mnt/data/beaver-list-python-run}
system_tools="$tool_root/venv"
standalone_tools="$tool_root/evidence/venv"
mkdir "$run"
mkdir "$run"/{wheels312,wheels314,profiles312,profiles314,published,system-link,split}
uv venv --python /usr/bin/python3.12 "$run/venv312"
uv venv --python "$standalone_tools/bin/python" "$run/venv314"

export CARGO_HOME=${CARGO_HOME:-/mnt/data/beaver-build/cargo}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-/mnt/data/beaver-build/python-client-target}
unset SQLITE3_INCLUDE_DIR SQLITE3_STATIC LIBSQLITE3_SYS_USE_PKG_CONFIG LD_LIBRARY_PATH PYTHONPATH
export RUSTC_BOOTSTRAP=1 RUSTFLAGS='-C instrument-coverage -Z coverage-options=branch' CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-1}
export TMPDIR="$run"
cd "$repo/spike/dict"
stdlib_so=$("$run/venv312/bin/python" -c 'import _sqlite3; print(_sqlite3.__file__)')
system_sqlite=$(ldd "$stdlib_so" | awk '$1 == "libsqlite3.so.0" {print $3}')
test -f "$system_sqlite"
ln -s "$system_sqlite" "$run/system-link/libsqlite3.so"
export SQLITE3_LIB_DIR="$run/system-link"
for version in 312 314; do
    tool_env="$system_tools"
    if [[ "$version" == 314 ]]; then
        tool_env="$standalone_tools"
    fi
    uv pip install --offline --python "$run/venv$version/bin/python" \
        coverage==7.17.5 pytest==9.2.0 pytest-asyncio==1.5.0 pydantic==2.14.4
    LLVM_PROFILE_FILE="$run/build-$version-%m.profraw" \
        "$tool_env/bin/maturin" build --locked -i "$tool_env/bin/python" -o "$run/wheels$version"
    uv pip install --offline --python "$run/venv$version/bin/python" --no-deps "$run/wheels$version/"*.whl
done
LLVM_PROFILE_FILE="$run/build-unit-%m-%p.profraw" PYO3_PYTHON=/usr/bin/python3.12 \
    cargo rustc --locked --lib --profile test --features python \
    --message-format=json -- -C link-arg=-lpython3.12 > "$run/native-unit-build.json"
unit=$(jq -er 'select(.profile.test and .executable) | .executable' "$run/native-unit-build.json")
cp "$repo/tests/unit/"test_{lists,dicts,queues,logs}.py "$run/published/"
cat > "$run/published/conftest.py" <<'PYTEST'
import sys

import pytest
import pytest_asyncio
import beaver_spike

sys.modules["beaver"] = beaver_spike


@pytest.fixture
def db_path(tmp_path):
    return tmp_path / "published.db"


@pytest_asyncio.fixture
async def async_db_mem(db_path):
    async with beaver_spike.AsyncBeaverDB(db_path) as db:
        yield db
PYTEST
git -C "$repo" show 01a1f7d:spike/dict/tests/list_oracle.py > "$run/list_oracle.py"
cd "$run"
export LLVM_PROFILE_FILE="$run/profiles312/%m-%p.profraw" COVERAGE_CORE=ctrace COVERAGE_FILE="$run/.coverage312"
tests="$repo/spike/dict/tests"
python="$run/venv312/bin/python"
coverage() {
    "$python" -m coverage run --branch --parallel-mode --source=beaver_spike "$@"
}
"$python" -c 'from beaver_spike import _native; print(_native.__file__)'
pytest_args=(-q -c /dev/null -o asyncio_default_fixture_loop_scope=function)
coverage -m pytest "${pytest_args[@]}" \
    "$tests/test_python_list.py" "$tests/test_python_queue.py" "$tests/test_python_log.py" "$tests/test_python_slice.py" \
    "$tests/test_native_runtime.py" "$tests/test_python_adapter.py" "$run/published"
coverage list_oracle.py
coverage "$tests/queue_oracle.py"
coverage "$tests/log_oracle.py"
coverage "$tests/python_contract.py"
"$python" "$tests/list_python_exchange.py" "$reference"
"$python" "$tests/log_python_exchange.py" "$reference"

# Repoint the stdlib extension at a second copy of the exact same DSO.
cp "$system_sqlite" "$run/split/libsqlite3-copy.so"
cp "$stdlib_so" "$run/split/"
"${PATCHELF:-patchelf}" --set-soname libsqlite3-copy.so "$run/split/libsqlite3-copy.so"
"${PATCHELF:-patchelf}" --replace-needed libsqlite3.so.0 "$run/split/libsqlite3-copy.so" \
    "$run/split/$(basename "$stdlib_so")"
version=$("$python" -c 'import sqlite3; print(sqlite3.sqlite_version)')
# Coverage.py itself imports sqlite3, so run the alternate loader first.
"$python" "$tests/split_sqlite.py" "$run/split" "$version"
LLVM_PROFILE_FILE="$run/native-unit-%m-%p.profraw" \
    "$unit" python::tests::empty_stream_read_does_not_call_python_or_consume_pending_bytes --exact

python="$run/venv314/bin/python"
export LLVM_PROFILE_FILE="$run/profiles314/%m-%p.profraw" COVERAGE_FILE="$run/.coverage314"
export COVERAGE_CORE=sysmon
coverage -m pytest "${pytest_args[@]}" "$tests/incompatible_sqlite.py" \
    "$tests/test_python_slice.py::test_filelike_interchange_and_late_invalid_input" \
    "$tests/test_python_slice.py::test_canceled_import_rolls_back_after_blocked_read" \
    "$tests/test_python_slice.py::test_untyped_import_failure_leaves_outer_transaction_usable" \
    "$tests/test_python_adapter.py::test_dict_validation_and_export"

# Python installations have different filenames. Keep separate reports so
# line and branch denominators are not doubled by site-packages paths.
host=$(rustc -vV | awk '/^host:/ {print $2}')
llvm="$(rustc --print sysroot)/lib/rustlib/$host/bin"
sources=("$repo/spike/dict/src/python.rs" "$repo/spike/dict/src/python/"{lists,queues,logs,sqlite}.rs
         "$repo/spike/dict/src/python_runtime.rs")
for version in 312 314; do
    export COVERAGE_FILE="$run/.coverage$version"
    python="$run/venv$version/bin/python"
    "$python" -m coverage combine
    "$python" -m coverage json -o "python-coverage$version.json"
    "$python" -m coverage report -m
    so=$("$python" -c 'from beaver_spike import _native; print(_native.__file__)')
    "$llvm/llvm-profdata" merge -sparse "profiles$version/" -o "rust$version.profdata"
    "$llvm/llvm-cov" export -num-threads=1 -skip-functions --instr-profile="rust$version.profdata" "$so" "${sources[@]}" > "rust$version.json"
    "$llvm/llvm-cov" export -num-threads=1 --format=lcov --instr-profile="rust$version.profdata" \
        "$so" "${sources[@]}" > "rust$version.lcov"
    "$llvm/llvm-cov" report --instr-profile="rust$version.profdata" "$so" "${sources[@]}"
    "$llvm/llvm-cov" show --show-branches=count --instr-profile="rust$version.profdata" \
        "$so" "${sources[@]}" > "rust-lines$version.txt"
done
"$llvm/llvm-profdata" merge -sparse native-unit-*.profraw -o rust-unit.profdata
"$llvm/llvm-cov" export -num-threads=1 -skip-functions --instr-profile=rust-unit.profdata "$unit" "${sources[@]}" > rust-unit.json
"$llvm/llvm-cov" export -num-threads=1 --format=lcov --instr-profile=rust-unit.profdata \
    "$unit" "${sources[@]}" > rust-unit.lcov
"$run/venv312/bin/python" "$tests/coverage_python_client.py"
