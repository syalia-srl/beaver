#!/usr/bin/env python3
"""Run against the combined #105 and #102 wheel.

From the repository root, use the combined wheel interpreter:
    "$PY30" spike/dict/tests/check_durable_pubsub_adapter.py "$PY25"
"""

import asyncio
import json
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

CHANNEL = "integration"
TABLE = "__beaver_pubsub_log__"


async def produce(path):
    from types import SimpleNamespace

    from beaver import AsyncBeaverDB, __version__, channels

    assert __version__ == "2.5.0"
    channels.time = SimpleNamespace(time=lambda: -100.0)
    async with AsyncBeaverDB(path) as db:
        with sqlite3.connect(path) as sql:
            sql.execute(
                f"INSERT INTO {TABLE} VALUES (?, ?, ?)", (5e9, CHANNEL, '"old"')
            )
            sql.commit()
            sql.execute(
                f"INSERT INTO {TABLE} VALUES (?, ?, ?)", (4e9, CHANNEL, '"pending"')
            )
            print("ready", flush=True)
            assert input() == "commit"
            sql.commit()
            sql.execute(f"DELETE FROM {TABLE} WHERE timestamp=5e9")
            sql.execute(
                f"INSERT INTO {TABLE} VALUES (?, ?, ?)", (5e9, CHANNEL, '"reinsert"')
            )
            sql.commit()
        await db.channel(CHANNEL).publish("backdated")


async def check(reference):
    from beaver_spike import AsyncBeaverDB

    with tempfile.TemporaryDirectory() as root:
        path = str(Path(root) / "shared.db")
        async with AsyncBeaverDB(path) as db:
            channel = db.channel(CHANNEL)
            engine = await db.pubsub_engine()
            child = subprocess.Popen(
                [reference, __file__, "--producer", path],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
            )
            try:
                assert (
                    await asyncio.wait_for(asyncio.to_thread(child.stdout.readline), 5)
                    == b"ready\n"
                )
                stream = channel.listen()
                first = asyncio.create_task(anext(stream))
                try:
                    while not channel._listeners:
                        await asyncio.sleep(0)
                    assert not first.done()

                    # This must register in the call, even if its forwarding task
                    # never runs before the external process commits.
                    queue = engine.subscribe(CHANNEL)
                    child.communicate(b"commit\n", timeout=5)
                    assert child.returncode == 0
                    expected = ["pending", "reinsert", "backdated"]
                    received = [
                        json.loads((await queue.get()).payload) for _ in expected
                    ]
                    assert received == expected, received
                    actual = [
                        (await first).payload,
                        (await anext(stream)).payload,
                        (await anext(stream)).payload,
                    ]
                    assert actual == expected, actual

                    # A second subscription must skip the older batch, even
                    # while the original subscription is still active.
                    late = engine.subscribe(CHANNEL)
                    await channel.publish("marker")
                    for listener in (queue, late):
                        assert json.loads((await listener.get()).payload) == "marker"
                    assert (await anext(stream)).payload == "marker"
                finally:
                    if not first.done():
                        first.cancel()
                        await asyncio.gather(first, return_exceptions=True)
                    await stream.aclose()
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait()


async def main():
    async with asyncio.timeout(15):
        if sys.argv[1] == "--producer":
            await produce(sys.argv[2])
        else:
            await check(sys.argv[1])
            print("3 deliveries on each subscription, then 1 marker")


if __name__ == "__main__":
    asyncio.run(main())
