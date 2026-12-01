"""Observe 2.5 read-only and writable opens against a separately live writer.

The page must not claim that a URI always sees or always ignores a WAL. This
probe records the exact conditions on the interpreter that runs it:

* a checkpointed baseline, then a separate writer process opens the file,
  disables ``wal_autocheckpoint``, commits a second row and stays alive;
* no checkpoint runs before the observations;
* normal, ``mode=ro`` and ``immutable=1`` reads; the real 2.5
  ``AsyncBeaverDB(read_only=True)`` and writable opens;
* file snapshots with and without ``-shm``;
* a post-checkpoint control and a fresh schema-in-WAL case;
* source hashes before and after every open.

Run it with the 2.5 interpreter:

    $PY25 plans/contract/probe_wal.py --json plans/contract/evidence/probe_wal.json
"""

from __future__ import annotations

import argparse
import asyncio
import hashlib
import importlib.metadata
import json
import os
import platform
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from beaver import AsyncBeaverDB

WRITER = r"""
import asyncio, sys
from beaver import AsyncBeaverDB

async def main(path, mode):
    db = await AsyncBeaverDB(path, pragma_wal=True).connect()
    await db.connection.execute("PRAGMA wal_autocheckpoint=0")
    if mode == "fresh":
        d = db.dict("hot")
        await d.set("before", "schema-only-in-wal")
        await d.set("after", "committed-in-wal")
    else:
        await db.dict("hot").set("after", "committed-in-wal")
    print("writer-ready", flush=True)
    await asyncio.sleep(120)

asyncio.run(main(sys.argv[1], sys.argv[2]))
"""


def digest(path: Path) -> str | None:
    try:
        return hashlib.sha256(path.read_bytes()).hexdigest()[:16]
    except FileNotFoundError:
        return None


def snapshot(path: Path) -> dict:
    result = {}
    for suffix in ("", "-wal", "-shm"):
        candidate = Path(str(path) + suffix)
        result[candidate.name] = {
            "sha": digest(candidate),
            "size": candidate.stat().st_size if candidate.exists() else None,
        }
    return result


def unchanged(before: dict, after: dict) -> bool:
    return before == after


def sql_read(path: Path, uri: str) -> dict:
    connection = sqlite3.connect(uri, uri=True)
    try:
        version = connection.execute("PRAGMA user_version").fetchone()[0]
        tables = connection.execute(
            "SELECT count(*) FROM sqlite_master WHERE type='table'"
        ).fetchone()[0]
        count = None
        rows = None
        if tables:
            has_table = connection.execute(
                "SELECT count(*) FROM sqlite_master WHERE name='__beaver_dicts__'"
            ).fetchone()[0]
            if has_table:
                count = connection.execute(
                    "SELECT count(*) FROM __beaver_dicts__ WHERE dict_name='hot'"
                ).fetchone()[0]
                rows = [
                    row[0]
                    for row in connection.execute(
                        "SELECT key FROM __beaver_dicts__ WHERE dict_name='hot' "
                        "ORDER BY key"
                    )
                ]
        return {
            "user_version": version,
            "tables": tables,
            "rows": count,
            "keys": rows,
        }
    finally:
        connection.close()


async def open_25(path: Path, read_only: bool) -> dict:
    try:
        db = await AsyncBeaverDB(str(path), read_only=read_only).connect()
    except Exception as exc:  # noqa: BLE001 - the probe records failures
        return {"ok": False, "error": f"{type(exc).__name__}: {exc}"}
    try:
        d = db.dict("hot")
        return {
            "ok": True,
            "count": await d.count(),
            "before": await d.fetch("before", None),
            "after": await d.fetch("after", None),
        }
    except Exception as exc:  # noqa: BLE001 - the probe records failures
        return {"ok": False, "error": f"{type(exc).__name__}: {exc}"}
    finally:
        await db.close()


def start_writer(path: Path, mode: str) -> subprocess.Popen:
    process = subprocess.Popen(
        [sys.executable, "-c", WRITER, str(path), mode],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    deadline = time.time() + 30
    while time.time() < deadline:
        line = process.stdout.readline()
        if line.strip() == "writer-ready":
            return process
        if line:
            continue
        if process.poll() is not None:
            stderr = process.stderr.read() if process.stderr else ""
            raise RuntimeError(f"writer exited early: {stderr}")
    process.kill()
    raise RuntimeError("writer did not become ready")


def stop_writer(process: subprocess.Popen) -> None:
    if process.poll() is None:
        process.send_signal(signal.SIGTERM)
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def observe_sql(path: Path, label: str, uri: str, observations: list[dict]) -> None:
    before = snapshot(path)
    try:
        result = sql_read(path, uri)
    except Exception as exc:  # noqa: BLE001 - the probe records failures
        result = {"error": f"{type(exc).__name__}: {exc}"}
    after = snapshot(path)
    observations.append(
        {
            "name": label,
            "mode": uri.split("?")[-1],
            "result": result,
            "source_before": before,
            "source_after": after,
            "source_unchanged": unchanged(before, after),
        }
    )


async def observe_25(
    path: Path, label: str, read_only: bool, observations: list[dict]
) -> None:
    before = snapshot(path)
    result = await open_25(path, read_only)
    after = snapshot(path)
    observations.append(
        {
            "name": label,
            "mode": "AsyncBeaverDB(read_only=True)" if read_only else "AsyncBeaverDB()",
            "result": result,
            "source_before": before,
            "source_after": after,
            "source_unchanged": unchanged(before, after),
        }
    )


def copy_snapshot(source: Path, target: Path, with_shm: bool) -> None:
    target.mkdir(parents=True, exist_ok=True)
    shutil.copy2(source, target / source.name)
    wal = Path(str(source) + "-wal")
    if wal.exists():
        shutil.copy2(wal, target / wal.name)
    if with_shm:
        shm = Path(str(source) + "-shm")
        if shm.exists():
            shutil.copy2(shm, target / shm.name)


async def main(json_path: Path | None) -> int:
    work = Path(tempfile.mkdtemp(prefix="beaver-wal-"))
    path = work / "hot.db"
    observations: list[dict] = []
    snapshots: list[dict] = []
    controls: list[dict] = []

    # Baseline: one committed, checkpointed row written by 2.5.
    db = await AsyncBeaverDB(str(path)).connect()
    try:
        await db.dict("hot").set("before", "checkpointed")
    finally:
        await db.close()
    baseline = snapshot(path)

    writer = start_writer(path, "live")
    try:
        wal = Path(str(path) + "-wal")
        if not wal.exists() or wal.stat().st_size == 0:
            raise RuntimeError("writer did not leave a non-empty -wal")
        wal_size = wal.stat().st_size

        observe_sql(path, "normal (mode=ro)", f"file:{path}?mode=ro", observations)
        observe_sql(path, "immutable=1", f"file:{path}?immutable=1", observations)
        await observe_25(path, "2.5 read_only=True", True, observations)
        await observe_25(path, "2.5 writable", False, observations)

        no_shm = work / "snapshot-no-shm"
        with_shm = work / "snapshot-with-shm"
        copy_snapshot(path, no_shm, with_shm=False)
        copy_snapshot(path, with_shm, with_shm=True)
        for label, directory in (
            ("snapshot db+wal", no_shm),
            ("snapshot db+wal+shm", with_shm),
        ):
            copied = directory / path.name
            before = snapshot(copied)
            sql_result = {
                "mode=ro": sql_read(copied, f"file:{copied}?mode=ro"),
                "immutable=1": sql_read(copied, f"file:{copied}?immutable=1"),
            }
            after = snapshot(copied)
            snapshots.append(
                {
                    "name": label,
                    "result": sql_result,
                    "source_before": before,
                    "source_after": after,
                    "source_unchanged": unchanged(before, after),
                }
            )
    finally:
        stop_writer(writer)

    # Post-checkpoint control: the same file after an explicit checkpoint.
    checkpoint = sqlite3.connect(str(path))
    try:
        checkpoint.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()
    finally:
        checkpoint.close()
    checkpointed = snapshot(path)
    observe_sql(path, "post-checkpoint normal", f"file:{path}?mode=ro", controls)
    observe_sql(path, "post-checkpoint immutable", f"file:{path}?immutable=1", controls)
    await observe_25(path, "post-checkpoint 2.5 read_only", True, controls)
    await observe_25(path, "post-checkpoint 2.5 writable", False, controls)

    # Fresh schema-in-WAL case: the writer creates the schema and both rows,
    # commits, and stays alive without a checkpoint.
    fresh = work / "fresh.db"
    fresh_writer = start_writer(fresh, "fresh")
    try:
        fresh_obs: list[dict] = []
        observe_sql(fresh, "fresh normal", f"file:{fresh}?mode=ro", fresh_obs)
        observe_sql(fresh, "fresh immutable=1", f"file:{fresh}?immutable=1", fresh_obs)
        await observe_25(fresh, "fresh 2.5 read_only=True", True, fresh_obs)
        await observe_25(fresh, "fresh 2.5 writable", False, fresh_obs)
    finally:
        stop_writer(fresh_writer)

    payload = {
        "versions": {
            "python": platform.python_version(),
            "sqlite": sqlite3.sqlite_version,
            "aiosqlite": importlib.metadata.version("aiosqlite"),
            "beaver": importlib.metadata.version("beaver-db"),
        },
        "baseline": baseline,
        "wal_bytes_before_observations": wal_size,
        "observations": observations,
        "snapshots": snapshots,
        "controls": controls,
        "fresh_schema_in_wal": fresh_obs,
        "checkpointed_after": checkpointed,
        "ok": True,
    }
    text = json.dumps(payload, indent=2, sort_keys=True).replace(str(work), "<temp>")
    if json_path:
        json_path.parent.mkdir(parents=True, exist_ok=True)
        json_path.write_text(text + "\n")
    print(text)
    return 0


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    sys.exit(asyncio.run(main(args.json)))
