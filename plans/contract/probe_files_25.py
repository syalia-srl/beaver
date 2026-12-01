"""Build synthetic files and check the 2.5 side of the compatibility matrix."""

from __future__ import annotations

import argparse
import asyncio
import hashlib
import json
import os
import sqlite3
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
from beaver import AsyncBeaverDB, BeaverDB, Secret  # noqa: E402
from beaver.migrate import migrate_database  # noqa: E402

LEGACY_DDL = [
    """CREATE TABLE beaver_dicts (dict_name TEXT NOT NULL, key TEXT NOT NULL,
       value TEXT NOT NULL, expires_at REAL, PRIMARY KEY (dict_name, key))""",
    """CREATE TABLE beaver_lists (list_name TEXT NOT NULL, item_order REAL NOT NULL,
       item_value TEXT NOT NULL, PRIMARY KEY (list_name, item_order))""",
    """CREATE TABLE beaver_collections (collection TEXT NOT NULL, item_id TEXT NOT NULL,
       item_vector BLOB, metadata TEXT, PRIMARY KEY (collection, item_id))""",
    """CREATE TABLE beaver_logs (log_name TEXT NOT NULL, timestamp REAL NOT NULL,
       data TEXT NOT NULL, PRIMARY KEY (log_name, timestamp))""",
    """CREATE TABLE beaver_blobs (store_name TEXT NOT NULL, key TEXT NOT NULL,
       data BLOB NOT NULL, metadata TEXT, PRIMARY KEY (store_name, key))""",
]


def tables(path: Path) -> int:
    with sqlite3.connect(path) as conn:
        return conn.execute(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table'"
        ).fetchone()[0]


def checkpoint(path: Path) -> None:
    """Fold any hot WAL into the main file.

    read_only=True opens with SQLite ``immutable=1``, which ignores a WAL.
    The fixture must checkpoint before a read-only consumer opens it; the
    difference is recorded as D20.
    """
    with sqlite3.connect(path) as conn:
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        conn.commit()


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def make_legacy(path: Path) -> None:
    with sqlite3.connect(path) as conn:
        for ddl in LEGACY_DDL:
            conn.execute(ddl)
        conn.execute(
            "INSERT INTO beaver_dicts VALUES ('__metadata__','version','\"1.3.0\"',NULL)"
        )
        conn.execute(
            "INSERT INTO beaver_dicts VALUES ('settings','theme','\"dark\"',NULL)"
        )
        conn.execute("INSERT INTO beaver_lists VALUES ('events',1.0,'\"first\"')")
        conn.execute("INSERT INTO beaver_lists VALUES ('events',2.0,'\"second\"')")
        conn.execute("INSERT INTO beaver_logs VALUES ('audit',1.0,'{\"n\": 1}')")
        conn.execute("INSERT INTO beaver_blobs VALUES ('files','a',?,NULL)", (b"abc",))
        conn.commit()


async def build_core(path: Path) -> None:
    db = await AsyncBeaverDB(str(path)).connect()
    try:
        await db.dict("settings").set("theme", "dark")
        await db.dict("settings").set(
            "password", Secret("correct horse battery staple").model_dump()
        )
        await db.dict("accounts", secret="correct horse battery staple").set(
            "ana", {"role": "admin"}
        )
        await db.list("events").push("first")
        await db.list("events").push("second")
        await db.queue("jobs").put({"n": 1}, 1.0)
        await db.log("audit").log({"n": 1})
        await db.blob("files").put("a", b"abc", {"kind": "x"})
        await db.docs("notes").index(body={"title": "alpha"}, id="1")
        await db.vectors("embeddings").set("a", [1.0, 0.0, 0.0])
        await db.vectors("embeddings").set("b", [0.0, 1.0, 0.0])
        await db.sketch("seen").add("ana")
        await db.sketch("seen").add("ben")
    finally:
        await db.close()


async def build_consumer(path: Path) -> None:
    db = await AsyncBeaverDB(str(path)).connect()
    try:
        await db.dict("settings").set("theme", "dark")
        await db.dict("settings").set(
            "password", Secret("correct horse battery staple").model_dump()
        )
        await db.dict("accounts", secret="correct horse battery staple").set(
            "ana", {"role": "admin"}
        )
        await db.list("events").push("first")
    finally:
        await db.close()
    with sqlite3.connect(path) as conn:
        conn.execute("CREATE TABLE orders (id INTEGER PRIMARY KEY, total REAL)")
        conn.execute("INSERT INTO orders VALUES (1, 9.5)")
        conn.execute("CREATE TABLE audit (id INTEGER PRIMARY KEY, note TEXT)")
        conn.execute("INSERT INTO audit VALUES (1, 'synthetic')")
        conn.commit()


async def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dir", type=Path, required=True)
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    args.dir.mkdir(parents=True, exist_ok=True)
    d = args.dir
    result: dict = {}

    await build_core(d / "core25.db")
    await build_consumer(d / "consumer25.db")
    for built in ("core25.db", "consumer25.db"):
        checkpoint(d / built)
    result["core25_tables"] = tables(d / "core25.db")
    result["consumer25_tables"] = tables(d / "consumer25.db")

    # application_id and user_version copies
    for name, pragma, value in (
        ("appid42.db", "application_id", 42),
        ("uv2.db", "user_version", 2),
    ):
        copy = d / name
        copy.write_bytes((d / "core25.db").read_bytes())
        with sqlite3.connect(copy) as conn:
            conn.execute(f"PRAGMA {pragma}={value}")
            conn.commit()
        checkpoint(copy)
    for name in ("appid42.db", "uv2.db"):
        try:
            db = await AsyncBeaverDB(str(d / name), read_only=True).connect()
            try:
                result[f"25_{name}"] = "ok"
            finally:
                await db.close()
        except Exception as exc:
            result[f"25_{name}"] = f"{type(exc).__name__}: {exc}"

    # The sync facade is the stated migration gate. Exercise the idioms a
    # downstream caller uses, on the same sanitized consumer file.
    sync: dict = {}
    with BeaverDB(str(d / "consumer25.db")) as db:
        account = db.dict("settings")
        sync["dict_get"] = account["theme"]
        sync["dict_len"] = len(account)
        sync["dict_keys"] = "theme" in list(account.keys())
        events = db.list("events")
        events.push("second")
        sync["list_index"] = events[0]
        sync["list_iter"] = list(events)
        sync["list_len"] = len(events)
        try:
            account["missing"]
            sync["missing_raises"] = False
        except KeyError:
            sync["missing_raises"] = True
        with db.dict("batch").batched() as batch:
            batch.set("a", 1)
            batch.set("b", 2)
        sync["batch_count"] = db.dict("batch").count()
        graph = db.graph("links")
        graph.link("ana", "ben", "knows")
        sync["graph_linked"] = graph.linked("ana", "ben", "knows")
        with db.lock("sync-lock"):
            sync["lock_acquired"] = True
    result["sync"] = sync

    # 1.x -> 2.5 copy migration
    make_legacy(d / "legacy1x.db")
    before = digest(d / "legacy1x.db")
    report = await migrate_database(str(d / "legacy1x.db"), str(d / "migrated.db"))
    checkpoint(d / "migrated.db")
    result["migration"] = {
        "total_rows": report.total_rows,
        "legacy_version": report.legacy_version,
        "source_unchanged": digest(d / "legacy1x.db") == before,
        "tables_after": tables(d / "migrated.db"),
        "refused_overwrite": False,
    }
    try:
        await migrate_database(str(d / "legacy1x.db"), str(d / "migrated.db"))
    except FileExistsError:
        result["migration"]["refused_overwrite"] = True

    text = json.dumps(result, indent=1, sort_keys=True)
    if args.json:
        args.json.write_text(text + "\n")
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(asyncio.run(main()))
