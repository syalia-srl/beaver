#!/usr/bin/env bash
# Build and verify the installed wheel with both coverage tools
set -euo pipefail
repo=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
run=$(realpath -m "${1:?Pass a new evidence directory}")
reference=$(realpath -s "${2:?Pass the Python executable with beaver-db 2.5.0 installed}")
mkdir "$run"
mkdir "$run"/{wheels,profiles,published}
uv venv --python 3.14 "$run/venv"
uv pip install --python "$run/venv/bin/python" maturin==1.16.0 coverage==7.17.5 pytest==9.2.0 pytest-asyncio==1.5.0 pydantic==2.14.4
export CARGO_HOME=${CARGO_HOME:-/mnt/data/beaver-build/cargo}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-/mnt/data/beaver-build/python-client-target}
export SQLITE3_LIB_DIR=${SQLITE3_LIB_DIR:-/mnt/data/beaver-runtime-build/sqlite}
export CC_wasm32_unknown_unknown=${CC_wasm32_unknown_unknown:-clang-18}
export LD_LIBRARY_PATH="$SQLITE3_LIB_DIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export RUSTC_BOOTSTRAP=1 RUSTFLAGS='-C instrument-coverage -Z coverage-options=branch' CARGO_BUILD_JOBS=4
cd "$repo/spike/dict"
LLVM_PROFILE_FILE="$run/build-%m.profraw" "$run/venv/bin/maturin" build --locked -i "$run/venv/bin/python" -o "$run/wheels"
uv pip install --python "$run/venv/bin/python" --force-reinstall --no-deps "$run"/wheels/*.whl
cp "$repo/tests/unit/test_lists.py" "$run/published/"
cat > "$run/published/conftest.py" <<'PYTEST'
import sys

import pytest_asyncio
import beaver_spike

sys.modules["beaver"] = beaver_spike


@pytest_asyncio.fixture
async def async_db_mem(tmp_path):
    async with beaver_spike.AsyncBeaverDB(tmp_path / "published.db") as db:
        yield db
PYTEST
git -C "$repo" show 01a1f7d:spike/dict/tests/list_oracle.py > "$run/list_oracle.py"
cd "$run"
export LLVM_PROFILE_FILE="$run/profiles/%p.profraw" COVERAGE_CORE=sysmon
unset PYTHONPATH
venv/bin/python -c 'from beaver_spike import _native; print(_native.__file__)'
venv/bin/python -m coverage run --branch --parallel-mode --source=beaver_spike -m pytest -q -c /dev/null -o asyncio_default_fixture_loop_scope=function "$repo/spike/dict/tests/test_python_list.py" "$repo/spike/dict/tests/test_python_slice.py" "$run/published"
venv/bin/python -m coverage run --branch --parallel-mode --source=beaver_spike list_oracle.py
venv/bin/python "$repo/spike/dict/tests/list_python_exchange.py" "$reference"
venv/bin/python -m coverage combine
venv/bin/python -m coverage json -o python-coverage.json
venv/bin/python -m coverage report -m
host=$(rustc -vV | awk '/^host:/ {print $2}')
llvm="$(rustc --print sysroot)/lib/rustlib/$host/bin"
so=$(find venv -name '_native*.so' -print -quit)
"$llvm/llvm-profdata" merge -sparse profiles -o rust.profdata
"$llvm/llvm-cov" export --instr-profile=rust.profdata "$so" "$repo/spike/dict/src/python.rs" "$repo/spike/dict/src/python/lists.rs" "$repo/spike/dict/src/python_runtime.rs" > rust.json
"$llvm/llvm-cov" report --instr-profile=rust.profdata "$so" "$repo/spike/dict/src/python.rs" "$repo/spike/dict/src/python/lists.rs" "$repo/spike/dict/src/python_runtime.rs"
"$llvm/llvm-cov" show --show-branches=count --instr-profile=rust.profdata "$so" "$repo/spike/dict/src/python.rs" "$repo/spike/dict/src/python/lists.rs" "$repo/spike/dict/src/python_runtime.rs" > rust-lines.txt
wc -l rust-lines.txt
