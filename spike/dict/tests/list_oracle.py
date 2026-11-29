"""Run reproducible operation sequences against an installed Python client."""

import asyncio
import os
import random
import tempfile
from pathlib import Path

if os.getenv("BEAVER_REFERENCE"):
    from beaver import AsyncBeaverDB
else:
    from beaver_spike import AsyncBeaverDB


async def check(path, seed):
    rng = random.Random(seed)
    reference = []
    db = AsyncBeaverDB(str(path))
    await db.connect()
    try:
        records = db.list("sequence")
        for turn in range(256):
            op = rng.choice(
                (
                    "push",
                    "prepend",
                    "insert",
                    "set",
                    "delete",
                    "pop",
                    "deque",
                    "slice",
                    "contains",
                )
            )
            value = rng.choice((None, False, "café", {"record": [turn, None]}, 7))
            index = rng.randrange(-len(reference) - 2, len(reference) + 3)
            if op == "push":
                await records.push(value)
                reference.append(value)
            elif op == "prepend":
                await records.prepend(value)
                reference.insert(0, value)
            elif op == "insert":
                await records.insert(index, value)
                reference.insert(max(0, index), value)
            elif op in ("set", "delete"):
                if -len(reference) <= index < len(reference):
                    if op == "set":
                        await records.set(index, value)
                        reference[index] = value
                    else:
                        await records.delete(index)
                        del reference[index]
                else:
                    try:
                        if op == "delete":
                            await records.delete(index)
                        else:
                            await records.set(index, value)
                    except IndexError:
                        pass
                    else:
                        raise AssertionError((seed, turn, op, index))
            elif op in ("pop", "deque"):
                result = await getattr(records, op)()
                assert result == (
                    reference.pop(-1 if op == "pop" else 0) if reference else None
                )
            elif op == "slice":
                window = slice(
                    index, rng.randrange(-len(reference) - 2, len(reference) + 3)
                )
                assert await records.get(window) == reference[window]
            else:
                assert await records.contains(value) == (value in reference)
            assert await records.count() == len(reference), (seed, turn, op)
            assert [v async for v in records] == reference, (seed, turn, op)
    finally:
        await db.close()
    reopened = AsyncBeaverDB(str(path))
    await reopened.connect()
    try:
        assert [v async for v in reopened.list("sequence")] == reference
    finally:
        await reopened.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        for seed in (17, 71, 2026):
            asyncio.run(check(Path(directory) / f"{seed}.db", seed))
    print("768 oracle steps and three database reopens passed")
