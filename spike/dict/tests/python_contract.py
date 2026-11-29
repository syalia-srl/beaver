import asyncio
import json
import os
import tempfile
from pathlib import Path

if os.environ.get("BEAVER_REFERENCE"):
    from beaver import AsyncBeaverDB
else:
    from beaver_spike import AsyncBeaverDB

CASES = json.loads(Path(__file__).with_name("cases.json").read_text())


async def run(path):
    db = AsyncBeaverDB(path)
    await db.connect()
    try:
        d = db.dict("contract")
        for op, args, expected in CASES:
            assert await getattr(d, op)(*args) == expected, op
        batch_dict = db.dict("bulk")
        async with batch_dict.batched() as batch:
            batch.set("a", 1)
            batch["b"] = 2
        assert await batch_dict.count() == 2
        try:
            async with batch_dict.batched() as batch:
                batch.set("c", 3)
                raise ValueError("abort batch")
        except ValueError:
            pass
        assert not await batch_dict.contains("c")
        async with db.transaction():
            await d.set("saved", {"v": 1})
            async with db.transaction():
                await d.set("nested", True)
        try:
            async with db.transaction():
                await d.delete("saved")
                await db.dict("other").set("temp", 1)
                raise ValueError("abort")
        except ValueError:
            pass
        assert await d.get("saved") == {"v": 1}
        assert not await db.dict("other").contains("temp")
        try:
            await d.get("missing")
        except KeyError:
            pass
        else:
            raise AssertionError("missing key must raise")
        await d.set("expires", 3, ttl_seconds=0.01)
        await asyncio.sleep(0.05)
        assert await d.fetch("expires", "expired") == "expired"
        assert dict([pair async for pair in d.items()]) == {
            "saved": {"v": 1},
            "nested": True,
        }
        ready = asyncio.Event()

        async def interrupted():
            async with db.transaction():
                await d.set("saved", "uncommitted")
                ready.set()
                await asyncio.Event().wait()

        task = asyncio.create_task(interrupted())
        await ready.wait()
        reader = asyncio.create_task(d.get("saved"))
        await asyncio.sleep(0.01)
        assert not reader.done()
        task.cancel()
        try:
            await task
        except asyncio.CancelledError:
            pass
        assert await asyncio.wait_for(reader, 3) == {"v": 1}
    finally:
        await db.close()
    reopened = AsyncBeaverDB(path)
    await reopened.connect()
    try:
        assert await reopened.dict("contract").get("saved") == {"v": 1}
    finally:
        await reopened.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        asyncio.run(run(str(Path(root) / "test.db")))
    print(
        f"{len(CASES)} shared cases plus transaction, cancellation, TTL and reopen checks passed"
    )
