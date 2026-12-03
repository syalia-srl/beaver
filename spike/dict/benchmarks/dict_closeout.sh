# Build and compare both releases on one local volume
set -euo pipefail

run=$(realpath -m "$1")
parent=$(git rev-parse "$2")
root=$(git rev-parse --show-toplevel)
crate="$root/spike/dict"
mkdir -p "$run"/{parent-source,results,data}
git -C "$root" archive "$parent" spike/dict | tar -x -C "$run/parent-source"
parent_crate="$run/parent-source/spike/dict"
# Compile the same probe against both implementations.
cp "$crate/examples/dict_read_cost.rs" "$parent_crate/examples/"
export CARGO_TARGET_DIR="$run/target"
{
    git -C "$root" rev-parse HEAD
    echo "parent=$parent"
    git -C "$root" status --porcelain
    cargo -V
    rustc -V
    "${DICT_PYTHON:-python3.12}" -VV
    uname -smr
    df -T "$run/data"
    nproc
    pkg-config --modversion sqlite3
    cat /proc/loadavg
} > "$run/results/provenance.txt"
for side in parent head; do
    source_path="$crate"
    if [[ "$side" == parent ]]; then
        source_path="$parent_crate"
    fi
    mkdir -p "$run/$side"
    uv venv --python "${DICT_PYTHON:-python3.12}" "$run/$side/venv"
    (
        cd "$source_path"
        uv tool run --with 'maturin>=1.8,<2' maturin build --release --locked \
            -i "$run/$side/venv/bin/python" -o "$run/$side"
        cargo build --release --locked --example dict_read_cost
    )
    cp "$CARGO_TARGET_DIR/release/examples/dict_read_cost" "$run/$side/"
    (cd "$run" && sha256sum "$side/"*.whl "$side/dict_read_cost") >> "$run/results/provenance.txt"
    uv pip install --python "$run/$side/venv/bin/python" "$run/$side/"*.whl
    (
        cd "$run/data"
        python="$run/$side/venv/bin/python"
        "$python" -c 'import sqlite3; print("cpython sqlite:", sqlite3.sqlite_version)'
        wheel_lib=$("$python" -c 'from beaver_spike import _native; print(_native.__file__)')
        py_lib=$("$python" -c 'import _sqlite3; print(_sqlite3.__file__)')
        for extension in "$wheel_lib" "$py_lib"; do
            echo "$extension"
            ldd "$extension"
        done
        sqlite_lib() {
            ldd "$1" | awk '/libsqlite3[.]so/ {print $3}'
        }
        wheel_sqlite=$(sqlite_lib "$wheel_lib")
        test -n "$wheel_sqlite"
        test "$wheel_sqlite" = "$(sqlite_lib "$py_lib")"
        test "$wheel_sqlite" = "$(sqlite_lib "$run/$side/dict_read_cost")"
    ) >> "$run/results/provenance.txt"
done

cd "$run/data"
for pair in "parent head" "head parent"; do
    for side in $pair; do
        "$run/$side/dict_read_cost" "$run/data" 3000 >> "$run/results/native-$side.jsonl"
        "$run/$side/venv/bin/python" "$crate/benchmarks/dict_read_cost.py" "$run/data" \
            >> "$run/results/wheel-$side.jsonl"
    done
done
"$run/head/venv/bin/python" "$crate/benchmarks/processes.py" "$run/data" \
    --parent-python "$run/parent/venv/bin/python" --operations 150 --batch-size 32 \
    --repeats 6 > "$run/results/processes.jsonl"
python3 "$crate/benchmarks/dict_closeout_summary.py" "$run/results/processes.jsonl" \
    > "$run/results/process-summary.jsonl"
cat /proc/loadavg >> "$run/results/provenance.txt"
echo "$(wc -l < "$run/results/processes.jsonl") matched process trials"
