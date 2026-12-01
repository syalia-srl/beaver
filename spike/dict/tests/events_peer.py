"""Peer process for the cross-process events test.

    python tests/events_peer.py listen FILE READY GO
    python tests/events_peer.py emit FILE READY GO

``listen`` attaches a bus, writes READY and prints the one event it receives
after GO. ``emit`` waits for READY, emits one event, writes GO and exits.
"""

import asyncio
import json
import sys
from pathlib import Path

from beaver_spike import AsyncBeaverDB


async def wait_for(path, timeout=30.0):
    deadline = asyncio.get_running_loop().time() + timeout
    while not Path(path).exists():
        if asyncio.get_running_loop().time() > deadline:
            raise AssertionError(f"timed out waiting for {path}")
        await asyncio.sleep(0.005)


async def listen(db, ready, go):
    received = []
    done = asyncio.Event()

    def callback(event):
        received.append(event.payload)
        done.set()

    await db.events("shared").attach("shared", callback)
    Path(ready).write_text("ready")
    await wait_for(go)
    await asyncio.wait_for(done.wait(), 30)
    print(json.dumps({"received": received}))


async def emit(db, ready, go):
    await wait_for(ready)
    await db.events("shared").emit("shared", {"from": "peer"})
    Path(go).write_text("go")
    print(json.dumps({"emitted": 1}))


async def main():
    action, path, ready, go = sys.argv[1:]
    async with AsyncBeaverDB(path) as db:
        if action == "listen":
            await listen(db, ready, go)
        elif action == "emit":
            await emit(db, ready, go)
        else:
            raise SystemExit(f"unknown action {action}")


asyncio.run(main())
