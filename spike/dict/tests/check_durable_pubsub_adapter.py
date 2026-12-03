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


async def check_memory(db_type, *, reference):
    async with db_type(":memory:") as db:
        channel = db.channel("audit")
        await channel.publish("retained")
        engine = await db.pubsub_engine()

        async def register():
            queue = engine.subscribe("audit")
            assert queue.empty()
            return queue

        async def expect(queue, payload):
            message = await asyncio.wait_for(queue.get(), 2)
            assert json.loads(message.payload) == payload, message

        async with db.transaction():
            await channel.publish("pending commit")
            first, second = await asyncio.gather(register(), register())
        for queue in (first, second):
            await expect(queue, "pending commit")
        assert [row.payload for row in await channel.history()] == [
            "retained",
            "pending commit",
        ]
        if reference:
            # The released poller can read its own uncommitted connection.
            # Committed-only delivery is checked on the native adapter below.
            return

        class Abort(Exception):
            pass

        try:
            async with db.transaction():
                await channel.clear()
                await channel.publish("pending rollback")
                after_rollback = await asyncio.create_task(register())
                raise Abort
        except Abort:
            pass
        assert [row.payload for row in await channel.history()] == [
            "retained",
            "pending commit",
        ]
        await channel.publish("after rollback")
        for queue in (first, second, after_rollback):
            await expect(queue, "after rollback")

        async with db.transaction():
            await channel.clear()
            await channel.publish("commit after clear")
            after_clear = await asyncio.create_task(register())
        for queue in (first, second, after_rollback, after_clear):
            await expect(queue, "commit after clear")
        assert [row.payload for row in await channel.history()] == [
            "commit after clear"
        ]

        # A separate open, even while the original is live, has its own
        # sequence and history. Its first write uses sequence one again.
        async with db_type(":memory:") as isolated:
            isolated_engine = await isolated.pubsub_engine()
            isolated_queue = isolated_engine.subscribe("audit")
            assert await isolated.channel("audit").history() == []
            await isolated.channel("audit").publish("isolated")
            await expect(isolated_queue, "isolated")
            assert [row.payload for row in await channel.history()] == [
                "commit after clear"
            ]

    async with db_type(":memory:") as fresh:
        assert await fresh.channel("audit").history() == []


async def memory_reference():
    from beaver import AsyncBeaverDB, __version__

    assert __version__ == "2.5.0"
    await check_memory(AsyncBeaverDB, reference=True)
    print("2.5.0 memory: 2 synchronous registrations and pending commit deliveries")


async def memory_wheel():
    from beaver_spike import AsyncBeaverDB

    await check_memory(AsyncBeaverDB, reference=False)
    print(
        "wheel memory: commit, rollback, clear, multiple tasks, isolation and lifetime passed"
    )


async def main():
    async with asyncio.timeout(15):
        if sys.argv[1] == "--producer":
            await produce(sys.argv[2])
        elif sys.argv[1] == "--memory-reference":
            await memory_reference()
        elif sys.argv[1] == "--memory-wheel":
            await memory_wheel()
        else:
            await asyncio.to_thread(
                subprocess.run,
                [sys.argv[1], "-I", __file__, "--memory-reference"],
                check=True,
                timeout=15,
            )
            await memory_wheel()
            await check(sys.argv[1])
            print("3 deliveries on each subscription, then 1 marker")


if __name__ == "__main__":
    asyncio.run(main())
