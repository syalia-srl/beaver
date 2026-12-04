#!/usr/bin/env python3
"""Prove the retained wheel is the installed package and the only engine.

Run with the interpreter that installed the candidate wheel:

    "$VENV/bin/python" tests/rc_wheel_smoke.py --wheel "$WHEEL"

It checks the production identity, both public database classes, the released
2.5 import paths, the installed native extension, and that no source-tree copy
or 2.5 storage engine answered the calls.
"""

from __future__ import annotations

import argparse
import asyncio
import hashlib
import importlib.metadata
import importlib.util
import json
import sqlite3
import sys
import tempfile
import zipfile
from pathlib import Path

EXPECTED_VERSION = "3.0.0rc1"


def installed_identity():
    distribution = importlib.metadata.distribution("beaver-db")
    assert distribution.version == EXPECTED_VERSION, distribution.version
    import beaver

    package = Path(beaver.__file__).resolve().parent
    prefix = Path(sys.prefix).resolve()
    assert package.is_relative_to(prefix), package
    assert "site-packages" in package.parts, package
    assert "spike/dict/python" not in str(package), package
    assert beaver.__version__ == EXPECTED_VERSION, beaver.__version__
    assert importlib.util.find_spec("beaver_spike") is None
    native = Path(beaver._native.__file__).resolve()
    assert native.suffix in (".so", ".pyd"), native
    assert native.parent == package, native
    return distribution, package, native


def import_contract():
    import beaver
    from beaver import (
        AsyncBeaverDB,
        BeaverDB,
        Document,
        Event,
        Secret,
        connect,
        q,
    )
    from beaver.core import BEAVER_DB_VERSION, BeaverLegacySchemaError
    from beaver.dicts import AsyncBeaverDict
    from beaver.errors import BeaverRemoteError, LocalOnlyError
    from beaver.lists import AsyncBeaverList
    from beaver.logs import AsyncBeaverLog
    from beaver.queues import AsyncBeaverQueue
    from beaver.security import Secret as SecuritySecret

    assert AsyncBeaverDB is beaver.AsyncBeaverDB
    assert BeaverDB is beaver.BeaverDB
    assert BEAVER_DB_VERSION == 1
    assert isinstance(BeaverLegacySchemaError("x"), Exception)
    assert isinstance(BeaverRemoteError("x"), Exception)
    assert isinstance(LocalOnlyError("x"), Exception)
    assert Secret is SecuritySecret
    assert q("items") is not None
    assert Document and Event and AsyncBeaverDict and AsyncBeaverList
    assert AsyncBeaverLog and AsyncBeaverQueue
    return sorted(
        name
        for name in (
            "core",
            "dicts",
            "lists",
            "logs",
            "queues",
            "security",
            "errors",
        )
        if importlib.util.find_spec(f"beaver.{name}")
    )


def synchronous_roundtrip(path: Path):
    from beaver import BeaverDB

    with BeaverDB(str(path)) as db:
        settings = db.dict("settings")
        settings.set("theme", "dark")
        assert settings.get("theme") == "dark"
        assert db.list("items").count() == 0
    with sqlite3.connect(path) as raw:
        assert raw.execute("PRAGMA user_version").fetchone() == (1,)
        tables = {
            row[0]
            for row in raw.execute("SELECT name FROM sqlite_schema WHERE type='table'")
        }
        assert "__beaver_dicts__" in tables
        assert not any(name.startswith("beaver_") for name in tables), tables
    return sorted(tables)


def asynchronous_roundtrip(path: Path):
    from beaver import AsyncBeaverDB, connect

    async def run():
        assert isinstance(connect(str(path), sync=False), AsyncBeaverDB)
        async with AsyncBeaverDB(str(path)) as db:
            await db.dict("async").set("k", {"n": 1})
            assert await db.dict("async").get("k") == {"n": 1}

    asyncio.run(run())
    # The base wheel stays local. With the remote extra installed, connect()
    # selects a client and opens no socket until the first call.
    try:
        remote = connect("https://example.invalid", sync=True)
    except ModuleNotFoundError as error:
        assert "httpx" in str(error) or "fastapi" in str(error), error
    else:
        remote.close()


def remote_extra(wheel: Path):
    """The transport modules ship, but only the remote extra pulls their deps."""
    with zipfile.ZipFile(wheel) as archive:
        names = archive.namelist()
        metadata_name = next(
            name for name in names if name.endswith(".dist-info/METADATA")
        )
        metadata = archive.read(metadata_name).decode("utf-8")
    assert "Provides-Extra: remote" in metadata, metadata
    for package in ("fastapi", "httpx"):
        assert any(
            line.startswith(f"Requires-Dist: {package}")
            and "extra ==" in line
            and "remote" in line
            for line in metadata.splitlines()
        ), metadata
        assert not any(
            line.startswith(f"Requires-Dist: {package}") and "extra ==" not in line
            for line in metadata.splitlines()
        ), metadata
    for module in ("api.py", "client.py", "server.py"):
        assert any(name.endswith(f"/{module}") for name in names), names
    return {"extra": "remote", "modules": ["api.py", "client.py", "server.py"]}


def wheel_matches(package: Path, wheel: Path):
    with zipfile.ZipFile(wheel) as archive:
        members = [
            name
            for name in archive.namelist()
            if name.startswith("beaver/") and not name.endswith("/")
        ]
        assert "beaver/_native" in {
            str(Path(n).with_suffix("")) for n in members
        } or any(
            n.startswith("beaver/_native.") and n.endswith((".so", ".pyd"))
            for n in members
        ), members
        for name in members:
            installed = package.parent / name
            if not installed.exists():
                continue
            assert installed.read_bytes() == archive.read(name), name
    return len(members)


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--wheel", type=Path)
    args = parser.parse_args(argv)
    distribution, package, native = installed_identity()
    modules = import_contract()
    with tempfile.TemporaryDirectory(prefix="beaver-rc-smoke-") as directory:
        root = Path(directory)
        tables = synchronous_roundtrip(root / "sync.db")
        asynchronous_roundtrip(root / "async.db")
    assert "aiosqlite" not in sys.modules, "a 2.5 storage dependency was imported"
    result = {
        "distribution": f"{distribution.metadata['Name']}=={distribution.version}",
        "package": str(package.relative_to(Path(sys.prefix).resolve())),
        "native": native.name,
        "compat_modules": modules,
        "tables": tables,
        "remote_extra": remote_extra(args.wheel) if args.wheel else None,
        "wheel_files": wheel_matches(package, args.wheel) if args.wheel else None,
        "wheel_sha256": (
            hashlib.sha256(args.wheel.read_bytes()).hexdigest() if args.wheel else None
        ),
    }
    print(json.dumps(result, indent=2, sort_keys=True))


if __name__ == "__main__":
    main(sys.argv[1:])
