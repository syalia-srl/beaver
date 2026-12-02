"""Installed 2.5 side of the 1.x migration differential lane.

Run this file with the interpreter that has ``beaver-db==2.5.0``. It never
imports the 3.0 wheel.
"""

from __future__ import annotations

import asyncio
import json
import sys


async def migrate(source: str, destination: str) -> dict:
    from beaver.migrate import format_report, migrate_database

    report = await migrate_database(source, destination)
    return {
        "dicts": report.dicts,
        "lists": report.lists,
        "documents": report.documents,
        "vectors": report.vectors,
        "copied": report.copied,
        "legacy_version": report.legacy_version,
        "total_rows": report.total_rows,
        "formatted": format_report(report),
    }


def format_plan(source: str) -> str:
    from beaver.migrate import format_report, plan_migration

    return format_report(plan_migration(source))


async def read(path: str, secret: str) -> dict:
    from beaver import AsyncBeaverDB

    db = await AsyncBeaverDB(path).connect()
    try:
        values = {
            "theme": await db.dict("settings").get("theme"),
            "list": [value async for value in db.list("events")],
            "log": [item.data for item in await db.log("audit").range()],
            "blob": list(await db.blob("media").get("k1")),
            "vector": list((await db.vectors("chunks").get("item-1")).vector),
            "match": [
                hit.document.id for hit in await db.docs("chunks").search("Habana")
            ],
            "sketch": await db.sketch("seen", capacity=1000, error_rate=0.01).count(),
            "encrypted": await db.dict("users", secret=secret).get("alice"),
        }
        return values
    finally:
        await db.close()


async def list_values(path: str, name: str) -> list:
    from beaver import AsyncBeaverDB

    db = await AsyncBeaverDB(path).connect()
    try:
        return [value async for value in db.list(name)]
    finally:
        await db.close()


async def list_write(path: str, name: str) -> list:
    from beaver import AsyncBeaverDB

    db = await AsyncBeaverDB(path).connect()
    try:
        target = db.list(name)
        await target.push("25-tail")
        await target.prepend("25-head")
        await target.insert(1, "25-second")
        await target.insert(0, "25-front")
        return [value async for value in target]
    finally:
        await db.close()


async def encrypted(path: str, secret: str) -> None:
    from beaver import AsyncBeaverDB

    db = await AsyncBeaverDB(path).connect()
    try:
        await db.dict("users", secret=secret).set("alice", {"role": "admin"})
        await db.dict("settings").set("theme", "dark")
        await db.dict("settings").set("lang", "es")
    finally:
        await db.close()


async def make_sketch(path: str, members: int) -> list[int]:
    from beaver import AsyncBeaverDB

    db = await AsyncBeaverDB(path).connect()
    try:
        sketch = db.sketch("seen", capacity=members, error_rate=0.01)
        for index in range(members):
            await sketch.add(f"member-{index}")
        count = await sketch.count()
    finally:
        await db.close()
    return [int(count)]


async def sketch_blob(path: str) -> list[int]:
    import sqlite3

    connection = sqlite3.connect(path)
    try:
        row = connection.execute(
            "SELECT capacity, error_rate, data FROM __beaver_sketches__ WHERE name='seen'"
        ).fetchone()
        return [row[0], row[1], list(row[2])]
    finally:
        connection.close()


def main() -> int:
    command = sys.argv[1]
    if command == "migrate":
        print(json.dumps(asyncio.run(migrate(sys.argv[2], sys.argv[3]))))
    elif command == "format-plan":
        print(json.dumps(format_plan(sys.argv[2])))
    elif command == "read":
        print(json.dumps(asyncio.run(read(sys.argv[2], sys.argv[3]))))
    elif command == "list":
        print(json.dumps(asyncio.run(list_values(sys.argv[2], sys.argv[3]))))
    elif command == "list-write":
        print(json.dumps(asyncio.run(list_write(sys.argv[2], sys.argv[3]))))
    elif command == "encrypted":
        asyncio.run(encrypted(sys.argv[2], sys.argv[3]))
    elif command == "make-sketch":
        print(json.dumps(asyncio.run(make_sketch(sys.argv[2], int(sys.argv[3])))))
    elif command == "sketch-blob":
        print(json.dumps(asyncio.run(sketch_blob(sys.argv[2]))))
    else:
        raise SystemExit(f"unknown command {command}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
