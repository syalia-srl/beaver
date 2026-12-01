"""Reference side of the Rust lock exchange test.

Run with a Python that has beaver-db==2.5.0 installed:

    python tests/lock_exchange_25.py write FILE
    python tests/lock_exchange_25.py hold FILE READY GO
    python tests/lock_exchange_25.py wait FILE READY GO
    python tests/lock_exchange_25.py verify FILE

``write`` leaves unrelated dict, list and log rows, releases ``shared`` and
leaves an expired ``crashed`` row that nobody released. ``hold`` takes
``shared`` and waits for the go file while the Rust side proves it cannot
acquire. ``wait`` runs the other direction: it fails a nonblocking acquire
while Rust holds, then blocks until Rust releases. ``verify`` waits for the
Rust-crashed row to expire, proves 2.5 can then take it, checks the unrelated
rows and adds one dict row for Rust to read.
"""

import asyncio
import sys
import time
from pathlib import Path

from beaver import AsyncBeaverDB


async def write(db):
    lock = db.lock("shared", lock_ttl=10)
    assert await lock.acquire() is True
    await lock.release()

    crashed = db.lock("crashed", lock_ttl=0.2)
    assert await crashed.acquire() is True
    # No release: closing the database leaves the row, as a crashed holder
    # does.

    await db.dict("shared").set("value", {"kind": "unrelated", "n": 1})
    todo = db.list("todo")
    await todo.push("first")
    await todo.push("second")
    await db.log("audit").log({"actor": "2.5", "n": 1})


async def hold(db, ready, go):
    lock = db.lock("shared", lock_ttl=10)
    assert await lock.acquire() is True
    Path(ready).write_text("held")
    deadline = time.time() + 30
    while not Path(go).exists():
        if time.time() > deadline:
            raise AssertionError("the go file never appeared")
        await asyncio.sleep(0.01)
    assert await lock.renew(5) is True
    await lock.release()


async def wait(db, ready, go):
    lock = db.lock("shared", lock_ttl=10)
    assert await lock.acquire(block=False) is False, "Rust did not hold the lock"
    # A second handle cannot renew the Rust holder's row.
    assert await db.lock("shared").renew(5) is False
    Path(ready).write_text("waiting")
    deadline = time.time() + 30
    while not Path(go).exists():
        if time.time() > deadline:
            raise AssertionError("the go file never appeared")
        await asyncio.sleep(0.01)
    assert await lock.acquire(timeout=10) is True
    await lock.release()


async def verify(db):
    deadline = time.time() + 10
    while time.time() < deadline:
        lock = db.lock("rust-crashed", lock_ttl=10)
        if await lock.acquire(timeout=1):
            await lock.release()
            break
        await asyncio.sleep(0.1)
    else:
        raise AssertionError("the Rust-crashed row never expired")

    assert await db.dict("shared").get("value") == {"kind": "unrelated", "n": 1}
    assert [x async for x in db.list("todo")] == ["first", "second"]
    rows = await db.log("audit").range()
    assert [row.data for row in rows] == [{"actor": "2.5", "n": 1}]
    await db.dict("verify").set("from", {"who": "2.5"})


async def main():
    phase, path = sys.argv[1:3]
    async with AsyncBeaverDB(path) as db:
        if phase == "write":
            await write(db)
        elif phase == "hold":
            await hold(db, sys.argv[3], sys.argv[4])
        elif phase == "wait":
            await wait(db, sys.argv[3], sys.argv[4])
        elif phase == "verify":
            await verify(db)
        else:
            raise SystemExit(f"unknown phase {phase!r}")


asyncio.run(main())
