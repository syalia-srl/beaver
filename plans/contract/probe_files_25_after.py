"""Check the 2.5 consumer side after the 3.0 writer runs."""

from __future__ import annotations

import argparse
import asyncio
import json
import shutil
import sqlite3
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
from beaver import AsyncBeaverDB  # noqa: E402


def table_names(path: Path) -> set[str]:
    with sqlite3.connect(path) as conn:
        return {
            row[0]
            for row in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")
        }


async def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dir", type=Path, required=True)
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    d = args.dir
    result: dict = {}

    db = await AsyncBeaverDB(str(d / "core25_for30.db"), read_only=True).connect()
    try:
        result["read_30_encrypted"] = await db.dict(
            "accounts", secret="correct horse battery staple"
        ).get("ben")
    finally:
        await db.close()

    db = await AsyncBeaverDB(str(d / "sketch30.db"), read_only=True).connect()
    try:
        try:
            count = await db.sketch("seen", capacity=1000, error_rate=0.01).count()
            result["sketch30_read"] = {"ok": True, "count": count}
        except Exception as exc:
            result["sketch30_read"] = {
                "ok": False,
                "error": f"{type(exc).__name__}: {exc}",
            }
    finally:
        await db.close()

    # 3.0 file reopened writable by 2.5 is a writer, not a consumer.
    writable = d / "vec30rw.db"
    shutil.copyfile(d / "vec30.db", writable)
    before = table_names(writable)
    db = await AsyncBeaverDB(str(writable)).connect()
    try:
        await db.dict("probe").set("k", 1)
    finally:
        await db.close()
    after = table_names(writable)
    result["writable_tables"] = {
        "before": len(before),
        "after": len(after),
        "added": sorted(after - before),
    }

    # The sanitized consumer fixture: 3.0 opened it, a raw shim wrote an app
    # table, and 2.5 now reopens read-only.
    db = await AsyncBeaverDB(str(d / "consumer25.db"), read_only=True).connect()
    try:
        result["consumer_reopen"] = {
            "dict": await db.dict("settings").get("theme"),
            "secret": await db.dict("settings").get("password"),
            "encrypted": await db.dict(
                "accounts", secret="correct horse battery staple"
            ).get("ana"),
        }
    finally:
        await db.close()
    with sqlite3.connect(d / "consumer25.db") as conn:
        result["consumer_reopen"]["orders"] = conn.execute(
            "SELECT COUNT(*) FROM orders"
        ).fetchone()[0]
        result["consumer_reopen"]["shim_rows"] = conn.execute(
            "SELECT COUNT(*) FROM graph_edges"
        ).fetchone()[0]

    text = json.dumps(result, indent=1, sort_keys=True)
    if args.json:
        args.json.write_text(text + "\n")
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(asyncio.run(main()))
