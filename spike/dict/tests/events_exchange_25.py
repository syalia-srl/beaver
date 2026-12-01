"""Reference side of the Rust events exchange test.

Run with a Python that has beaver-db==2.5.0 installed:

    python tests/events_exchange_25.py write FILE
    python tests/events_exchange_25.py verify FILE
    python tests/events_exchange_25.py schema FILE
    python tests/events_exchange_25.py live FILE READY GO
    python tests/events_exchange_25.py publish FILE READY GO

``write`` emits three events and leaves unrelated dict, list and log rows.
``verify`` checks the Rust envelopes, appends two events and reports the
unrelated row counts. ``live`` attaches a bus, signals READY and prints the one
event it receives after GO. ``publish`` waits for READY, emits one event,
signals GO and exits.
"""

import asyncio
import json
import sqlite3
import sys
import time
from pathlib import Path

from beaver import AsyncBeaverDB


CHANNEL = "__events_shared__"


async def write(db):
    events = db.events("shared")
    for index in range(3):
        await events.emit("shared", {"from": "2.5", "index": index})
    await db.dict("shared").set("value", {"kind": "unrelated", "n": 1})
    todo = db.list("todo")
    await todo.push("first")
    await todo.push("second")
    await db.log("audit").log({"actor": "2.5", "n": 1})
    print(json.dumps({"count": len(await db.channel(CHANNEL).history())}))


async def verify(db):
    history = await db.channel(CHANNEL).history()
    payloads = [message.payload["payload"] for message in history]
    assert payloads[:3] == [
        {"from": "2.5", "index": index} for index in range(3)
    ], payloads
    assert any(
        isinstance(payload, dict) and payload.get("from") == "rust"
        for payload in payloads
    ), payloads
    indices = [payload["index"] for payload in payloads if "index" in payload]
    assert indices == sorted(indices), indices
    for index in range(2):
        await db.events("shared").emit("shared", {"from": "2.5", "index": 10 + index})
    print(json.dumps({"count": len(await db.channel(CHANNEL).history())}))


async def schema(path):
    connection = sqlite3.connect(path)
    try:
        row = connection.execute(
            "SELECT sql FROM sqlite_master WHERE name='__beaver_pubsub_log__'"
        ).fetchone()
        indexes = connection.execute(
            "SELECT name, COALESCE(sql, '') FROM sqlite_master WHERE type='index'"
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
                        (name, " ".join(sql.split())) for name, sql in indexes
                    ),
                    "columns": [
                        [column[1], column[2], column[3]] for column in columns
                    ],
                }
            )
        )
    finally:
        connection.close()


async def live(db, ready, go):
    received = []
    done = asyncio.Event()

    def callback(event):
        received.append(event.payload)
        done.set()

    await db.events("shared").attach("shared", callback)
    engine = await db.pubsub_engine()
    deadline = time.time() + 30
    while not engine._listeners.get(CHANNEL):
        if time.time() > deadline:
            raise AssertionError("the listener never registered")
        await asyncio.sleep(0.005)
    Path(ready).write_text("ready")
    deadline = time.time() + 30
    while not Path(go).exists():
        if time.time() > deadline:
            raise AssertionError("the publisher never started")
        await asyncio.sleep(0.005)
    await asyncio.wait_for(done.wait(), 30)
    print(json.dumps({"received": received}))


async def publish(db, ready, go):
    deadline = time.time() + 30
    while not Path(ready).exists():
        if time.time() > deadline:
            raise AssertionError("the listener never registered")
        await asyncio.sleep(0.005)
    await db.events("shared").emit("shared", {"from": "2.5"})
    Path(go).write_text("go")
    print(json.dumps({"published": 1}))


AUTO_CHANNEL = "__events_dict:x__"


async def auto_listen(db, ready, go):
    """Attach to the automatic events of dict `x` and print the first one."""
    received = []
    done = asyncio.Event()

    def callback(event):
        received.append({"event": event.event, "payload": event.payload})
        done.set()

    manager = db.dict("x")
    await manager.events.attach("set", callback)
    engine = await db.pubsub_engine()
    deadline = time.time() + 30
    while not engine._listeners.get(AUTO_CHANNEL):
        if time.time() > deadline:
            raise AssertionError("the automatic-event listener never registered")
        await asyncio.sleep(0.005)
    Path(ready).write_text("ready")
    deadline = time.time() + 30
    while not Path(go).exists():
        if time.time() > deadline:
            raise AssertionError("the writer never started")
        await asyncio.sleep(0.005)
    await asyncio.wait_for(done.wait(), 30)
    print(json.dumps({"received": received}))


async def auto_write(db, ready, go, cold="0"):
    """Write dict `x` after the listener is ready.

    `cold=1` leaves the manager's bus unopened, which is 2.5's no-event path.
    """
    manager = db.dict("x")
    if cold != "1":
        _ = manager.events
    Path(ready).write_text("ready")
    deadline = time.time() + 30
    while not Path(go).exists():
        if time.time() > deadline:
            raise AssertionError("the listener never started")
        await asyncio.sleep(0.005)
    await manager.set("k", {"n": 1})
    print(json.dumps({"written": 1}))


async def main():
    action, path, *rest = sys.argv[1:]
    db = await AsyncBeaverDB(path).connect()
    try:
        if action == "write":
            await write(db)
        elif action == "verify":
            await verify(db)
        elif action == "schema":
            await schema(path)
        elif action == "live":
            await live(db, *rest)
        elif action == "publish":
            await publish(db, *rest)
        elif action == "auto-listen":
            await auto_listen(db, *rest)
        elif action == "auto-write":
            await auto_write(db, *rest)
        else:
            raise SystemExit(f"unknown action {action}")
    finally:
        await db.close()


asyncio.run(main())
