"""Reference side of the Rust channel exchange test.

Run with a Python that has beaver-db==2.5.0 installed:

    python tests/channel_exchange_25.py write FILE
    python tests/channel_exchange_25.py verify FILE
    python tests/channel_exchange_25.py schema FILE
    python tests/channel_exchange_25.py live FILE READY GO
    python tests/channel_exchange_25.py publish FILE READY GO

``write`` leaves three shared messages and unrelated dict, list and log rows.
``verify`` checks it reads the Rust messages, appends two and reports the
unrelated row counts. ``live`` subscribes, signals READY and prints the one
message it receives after GO. ``publish`` waits for READY, publishes one
message on the live channel, signals GO and exits.
"""

import asyncio
import json
import sqlite3
import sys
import time
from pathlib import Path
from types import SimpleNamespace

from beaver import AsyncBeaverDB, channels

assert __import__("beaver").__version__ == "2.5.0"


async def write(db):
    channel = db.channel("shared")
    for index in range(3):
        await channel.publish({"from": "2.5", "index": index})
    await db.dict("shared").set("value", {"kind": "unrelated", "n": 1})
    todo = db.list("todo")
    await todo.push("first")
    await todo.push("second")
    await db.log("audit").log({"actor": "2.5", "n": 1})
    print(json.dumps({"count": await channel.count()}))


async def verify(db):
    channel = db.channel("shared")
    history = await channel.history()
    payloads = [message.payload for message in history]
    assert payloads[:3] == [
        {"from": "2.5", "index": index} for index in range(3)
    ], payloads
    assert any(
        isinstance(payload, dict) and payload.get("from") == "rust"
        for payload in payloads
    ), payloads
    assert payloads == sorted(payloads, key=lambda payload: payload["index"])
    for index in range(2):
        await channel.publish({"from": "2.5", "index": 10 + index})
    print(json.dumps({"count": await channel.count(), "payloads": payloads}))


async def schema(path):
    connection = sqlite3.connect(path)
    try:
        row = connection.execute(
            "SELECT sql FROM sqlite_master WHERE name='__beaver_pubsub_log__'"
        ).fetchone()
        indexes = connection.execute(
            "SELECT name, sql FROM sqlite_master WHERE type='index'"
            " AND tbl_name='__beaver_pubsub_log__' ORDER BY name"
        ).fetchall()
        columns = connection.execute(
            "PRAGMA table_xinfo('__beaver_pubsub_log__')"
        ).fetchall()
        print(
            json.dumps(
                {
                    "table": " ".join(row[0].split()),
                    "indexes": sorted(
                        (name, " ".join((sql or "").split())) for name, sql in indexes
                    ),
                    "columns": columns,
                }
            )
        )
    finally:
        connection.close()


async def live(db, ready, go):
    channel = db.channel("live")
    received = []

    async def consume():
        async for message in channel.listen():
            received.append(message.payload)
            break

    task = asyncio.create_task(consume())
    engine = await db.pubsub_engine()
    deadline = time.time() + 30
    while not engine._listeners.get("live"):
        if time.time() > deadline:
            raise AssertionError("the listener never registered")
        await asyncio.sleep(0.005)
    Path(ready).write_text("ready")
    deadline = time.time() + 30
    while not Path(go).exists():
        if time.time() > deadline:
            raise AssertionError("the go file never appeared")
        await asyncio.sleep(0.01)
    await asyncio.wait_for(task, 30)
    print(json.dumps({"received": received}))


async def publish(db, ready, go):
    deadline = time.time() + 30
    while not Path(ready).exists():
        if time.time() > deadline:
            raise AssertionError("the ready file never appeared")
        await asyncio.sleep(0.01)
    channels.time = SimpleNamespace(time=lambda: 4_000_000_001.0)
    await db.channel("live").publish({"from": "2.5"})
    Path(go).write_text("published")
    print(json.dumps({"published": True}))


async def main():
    mode, path = sys.argv[1], sys.argv[2]
    db = AsyncBeaverDB(path)
    await db.connect()
    try:
        if mode == "write":
            await write(db)
        elif mode == "verify":
            await verify(db)
        elif mode == "schema":
            await schema(path)
        elif mode == "future-before":
            channels.time = SimpleNamespace(time=lambda: 4_000_000_000.0)
            await db.channel("live").publish({"from": "2.5 before registration"})
        elif mode == "live":
            await live(db, sys.argv[3], sys.argv[4])
        elif mode == "publish":
            await publish(db, sys.argv[3], sys.argv[4])
        else:
            raise SystemExit(f"unknown mode: {mode}")
    finally:
        await db.close()


asyncio.run(main())
