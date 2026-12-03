"""Check the 3.0 side of the compatibility matrix and write 3.0 files."""

from __future__ import annotations

import argparse
import asyncio
import json
import shutil
import sqlite3
import sys
from pathlib import Path

from beaver_spike import AsyncBeaverDB


async def read_core(path: Path) -> dict:
    db = await AsyncBeaverDB(str(path)).connect()
    try:
        await db.dict("accounts", secret="correct horse battery staple").set(
            "ben", {"role": "reader"}
        )
        vectors = db.vectors("embeddings", dim=3)
        return {
            "dict": await db.dict("settings").get("theme"),
            "secret": await db.dict("settings").get("password"),
            "encrypted": await db.dict(
                "accounts", secret="correct horse battery staple"
            ).get("ana"),
            "list": [item async for item in db.list("events")],
            "queue": await db.queue("jobs").count(),
            "log": await db.log("audit").count(),
            "blob": (await db.blob("files").get("a")).decode(),
            "docs": (await db.docs("notes").get("1")).body,
            "vectors": await vectors.count(),
            "vector_get": (await vectors.get("a")).vector,
            "sketch": await db.sketch("seen").count(),
        }
    finally:
        await db.close()


async def read_migrated(path: Path) -> dict:
    db = await AsyncBeaverDB(str(path)).connect()
    try:
        return {
            "dict": await db.dict("settings").get("theme"),
            "list": [item async for item in db.list("events")],
            "log": await db.log("audit").count(),
            "blob": (await db.blob("files").get("a")).decode(),
        }
    finally:
        await db.close()


async def build_sketch(path: Path) -> dict:
    db = await AsyncBeaverDB(str(path)).connect()
    try:
        sketch = db.sketch("seen", capacity=1000, error_rate=0.01)
        await sketch.add("ana")
        await sketch.add("ben")
        return {"count": await sketch.count(), "bytes": len(await sketch.to_bytes())}
    finally:
        await db.close()


async def build_vectors(path: Path) -> dict:
    db = await AsyncBeaverDB(str(path)).connect()
    try:
        vectors = db.vectors("embeddings", dim=3, metric="cosine")
        await vectors.set("a", [1.0, 0.0, 0.0])
        await vectors.set("b", [0.0, 1.0, 0.0])
        return {"count": await vectors.count(), "stats": await vectors.stats()}
    finally:
        await db.close()


async def consumer(path: Path) -> dict:
    db = await AsyncBeaverDB(str(path)).connect()
    open_result: dict = {}
    try:
        open_result["dict"] = await db.dict("settings").get("theme")
        open_result["secret"] = await db.dict("settings").get("password")
        open_result["encrypted"] = await db.dict(
            "accounts", secret="correct horse battery staple"
        ).get("ana")
        # The 3.0 Python surface has no raw connection. The shim is a separate
        # connection on the same WAL file, which is what a downstream app does.
        with sqlite3.connect(path) as conn:
            conn.execute(
                "CREATE TABLE IF NOT EXISTS graph_edges (source TEXT, target TEXT)"
            )
            conn.execute("INSERT INTO graph_edges VALUES ('ana','ben')")
            conn.commit()
            open_result["shim_rows"] = conn.execute(
                "SELECT COUNT(*) FROM graph_edges"
            ).fetchone()[0]
        open_result["orders"] = 1
    finally:
        await db.close()
    return open_result


async def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dir", type=Path, required=True)
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    d = args.dir
    result: dict = {}
    # 3.0 has no read-only open. Work on a copy so the 2.5 producer file stays
    # available for the 2.5 consumer phase, and record what the open changes.
    work = d / "core25_for30.db"
    shutil.copyfile(d / "core25.db", work)
    before = sqlite3.connect(work)
    result["tables_before_30_open"] = before.execute(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table'"
    ).fetchone()[0]
    before.close()
    result["read_core25"] = await read_core(work)
    after = sqlite3.connect(work)
    result["tables_after_30_open"] = after.execute(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table'"
    ).fetchone()[0]
    rows = (
        after.execute(
            "SELECT name, length(data) FROM __beaver_sketches_v2__"
        ).fetchall()
        if after.execute(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='__beaver_sketches_v2__')"
        ).fetchone()[0]
        else []
    )
    result["legacy_sketch_rows"] = [tuple(row) for row in rows]
    after.close()
    result["read_migrated"] = await read_migrated(d / "migrated.db")

    for name in ("appid42.db", "uv2.db"):
        try:
            db = await AsyncBeaverDB(str(d / name)).connect()
            await db.close()
            result[f"30_{name}"] = "ok"
        except Exception as exc:
            result[f"30_{name}"] = f"{type(exc).__name__}: {exc}"

    result["sketch30"] = await build_sketch(d / "sketch30.db")
    result["vectors30"] = await build_vectors(d / "vec30.db")
    result["consumer"] = await consumer(d / "consumer25.db")
    import sqlite3 as _sqlite

    for built in ("core25.db", "sketch30.db", "vec30.db", "consumer25.db"):
        with _sqlite.connect(d / built) as conn:
            conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            conn.commit()

    text = json.dumps(result, indent=1, sort_keys=True)
    if args.json:
        args.json.write_text(text + "\n")
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(asyncio.run(main()))
