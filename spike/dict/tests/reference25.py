"""Load the released 2.5 package beside the candidate ``beaver`` package.

The production wheel owns the ``beaver`` import, so a same-process comparison
with 2.5 can no longer use two top-level names. This helper asks a reference
interpreter for its installed 2.5 package, copies that pure-Python tree into a
temporary directory as ``beaver25`` and imports the copy. The package uses
relative imports except in ``beaver/cli``, which these suites never touch.

Set ``BEAVER_25_PYTHON`` (or ``REFERENCE_PYTHON``) to an interpreter whose
``beaver-db`` is exactly 2.5.0. Without it ``load`` returns ``None`` and the
differential lanes skip.
"""

from __future__ import annotations

import importlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

_cache: dict[str, object] = {}


def python() -> str | None:
    return os.environ.get("BEAVER_25_PYTHON") or os.environ.get("REFERENCE_PYTHON")


_checked: str | None = None


def _inspect(interpreter: str):
    script = (
        "import json,pathlib,beaver;"
        "location=pathlib.Path(beaver.__file__).resolve();"
        "assert 'site-packages' in location.parts, location;"
        "assert 'spike/dict/python' not in str(location), location;"
        "print(json.dumps({'version': beaver.__version__,"
        "'path': str(location.parent)}))"
    )
    result = subprocess.run(
        [interpreter, "-I", "-c", script], capture_output=True, text=True
    )
    if result.returncode != 0:
        return None
    try:
        return json.loads(result.stdout)
    except json.JSONDecodeError:
        return None


def interpreter() -> str | None:
    """The interpreter whose installed ``beaver-db`` is exactly 2.5.0."""
    global _checked
    candidate = python()
    if candidate is None:
        return None
    if _checked == candidate:
        return candidate
    source = _inspect(candidate)
    if source is None or source.get("version") != "2.5.0":
        return None
    _checked = candidate
    return candidate


def run(script: str | os.PathLike, *arguments: object, cwd=None) -> str:
    """Run a released-side script in a clean 2.5 process.

    ``-E -s`` ignore ``PYTHONPATH`` and user site-packages; the script's own
    directory is the only extra path, which keeps a source checkout from
    shadowing the installed distribution.
    """
    released = interpreter()
    if released is None:
        raise RuntimeError(
            "BEAVER_25_PYTHON must name an interpreter with beaver-db==2.5.0"
        )
    completed = subprocess.run(
        [released, "-E", "-s", str(script), *map(str, arguments)],
        cwd=cwd,
        capture_output=True,
        text=True,
    )
    if completed.returncode != 0:
        raise AssertionError(
            f"released 2.5 child failed ({completed.returncode}): "
            f"{completed.stdout}\n{completed.stderr}"
        )
    return completed.stdout


def load():
    """Return the installed 2.5 package as ``beaver25``, or ``None``."""
    if "module" in _cache:
        return _cache["module"]
    interpreter = python()
    source = _inspect(interpreter) if interpreter else None
    if source is None or source.get("version") != "2.5.0":
        _cache["module"] = None
        return None
    target = Path(tempfile.mkdtemp(prefix="beaver25-"))
    shutil.copytree(source["path"], target / "beaver25")
    sys.path.insert(0, str(target))
    module = importlib.import_module("beaver25")
    _cache.update(module=module, directory=target, interpreter=interpreter)
    return module


def require():
    module = load()
    if module is None:
        raise RuntimeError(
            "BEAVER_25_PYTHON must name an interpreter with beaver-db==2.5.0"
        )
    return module
