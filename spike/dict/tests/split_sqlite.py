"""Expose two independent copies of one SQLite build in CPython on glibc."""

import os
import sys
from pathlib import Path

split, expected = sys.argv[1:]
original_flags = sys.getdlopenflags()
sys.path.insert(0, split)
sys.setdlopenflags(original_flags | os.RTLD_DEEPBIND)
try:
    import _sqlite3
finally:
    sys.setdlopenflags(original_flags)
    sys.path.pop(0)

assert Path(_sqlite3.__file__).parent == Path(split)
assert _sqlite3.sqlite_version == expected

import pytest
from beaver_spike import _native

mappings = Path("/proc/self/maps").read_text()
assert "libsqlite3-copy.so" in mappings and "libsqlite3.so.0" in mappings
assert _native.__file__
raise SystemExit(
    pytest.main(
        [
            "-q",
            "-c",
            "/dev/null",
            "-o",
            "asyncio_default_fixture_loop_scope=function",
            str(Path(__file__).with_name("incompatible_sqlite.py")),
        ]
    )
)
