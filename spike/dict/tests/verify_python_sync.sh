#!/usr/bin/env bash
# Build, clean-install and verify the sync wheel and 2.5 reference.
set -euo pipefail

root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
output=$(realpath -m "$1")
mkdir -p "$output"
if [[ "$output" == "$root" || "$output" == "$root/"* ]]; then
    echo "Use an output directory outside the checkout." >&2
    exit 1
fi

uv build --wheel --python 3.12 --out-dir "$output/dist" "$root/spike/dict"
wheels=("$output"/dist/*.whl)
test "${#wheels[@]}" -eq 1
wheel=${wheels[0]}
uv venv --clear "$output/native" --python 3.12
uv venv --clear "$output/released" --python 3.12
uv pip install --no-cache --python "$output/native/bin/python" "$wheel" pytest pytest-asyncio pytest-timeout
uv pip install --no-cache --python "$output/released/bin/python" beaver-db==2.5.0

cd "$output"
{
    git -C "$root" log -1 --format='head=%H'
    test -z "$(git -C "$root" status --porcelain --untracked-files=all)"
    rustc --version
    uv --version
    sha256sum "$wheel"
    "$output/released/bin/python" -I -c 'import importlib.metadata as m; print("reference=beaver-db==" + m.version("beaver-db"))'
    "$output/native/bin/python" -I - "$wheel" <<'PY'
import importlib.metadata
import pathlib
import sys
import zipfile

import beaver_spike
from beaver_spike import _native

root = pathlib.Path(sys.prefix).resolve()
package = pathlib.Path(beaver_spike.__file__).resolve().parent
assert package.is_relative_to(root) and "site-packages" in package.parts, package
assert pathlib.Path(_native.__file__).resolve().parent == package
distribution = importlib.metadata.distribution("beaver-dict-spike")
assert distribution.version == beaver_spike.__version__
with zipfile.ZipFile(sys.argv[1]) as wheel:
    installed = [name for name in wheel.namelist() if name.startswith("beaver_spike/") and not name.endswith("/")]
    assert "beaver_spike/sync.py" in installed
    assert f"beaver_spike/{pathlib.Path(_native.__file__).name}" in installed
    for name in installed:
        assert (package.parent / name).read_bytes() == wheel.read(name), name
print(f"{distribution.metadata['Name']}=={distribution.version}: {package}")
print(f"{len(installed)} installed package files match the wheel")
PY
} > identity.txt
cat identity.txt
timeout 90 "$output/released/bin/python" -I "$root/plans/contract/probe_sync.py" released released.json
timeout 90 "$output/native/bin/python" -I "$root/plans/contract/probe_sync.py" native native.json
"$output/native/bin/python" -I "$root/plans/contract/probe_sync.py" --compare released.json native.json
timeout 20 "$output/released/bin/python" -I "$root/plans/contract/probe_sync_review.py" released archived.db released-review.json
timeout 20 "$output/native/bin/python" -I "$root/plans/contract/probe_sync_review.py" native archived.db native-review.json
"$output/native/bin/python" -I -m pytest -o asyncio_default_fixture_loop_scope=function --timeout=15 --import-mode=importlib -q \
    "$root/spike/dict/tests/test_python_sync.py" \
    "$root/spike/dict/tests/test_python_slice.py" \
    "$root/spike/dict/tests/test_python_docs.py"
