"""Compare the public async queue API with a heap ordered by priority and insertion."""

import argparse
import asyncio
import heapq
import json
import math
import random
from pathlib import Path
from tempfile import TemporaryDirectory


async def verify(factory, path, seed):
    rng = random.Random(seed)
    heaps = {"jobs": [], "other": []}
    previous_timestamps = {}
    database = factory(str(path))
    await database.connect()
    try:
        for turn in range(128):
            name = rng.choice(tuple(heaps))
            queue = database.queue(name)
            heap = heaps[name]
            action = rng.choices(["put", "get", "peek", "clear"], [11, 5, 3, 1])[0]
            if action == "put":
                priority = rng.choice([-9, -0.5, 0, 0, 1, 2.25])
                data = rng.choice([None, False, "café", ["same"], {"id": turn}])
                await queue.put(data, priority=priority)
                heapq.heappush(heap, (priority, turn, data))
            elif action == "clear":
                await queue.clear()
                heap.clear()
            elif action == "get":
                if heap:
                    item = await queue.get(block=False)
                    priority, _, data = heapq.heappop(heap)
                    assert (item.priority, item.data) == (priority, data)
                else:
                    try:
                        await queue.get(block=False)
                    except IndexError:
                        pass
                    else:
                        raise AssertionError(
                            "Nonblocking get on an empty queue must raise IndexError"
                        )
            else:
                item = await queue.peek()
                assert (None if item is None else (item.priority, item.data)) == (
                    (heap[0][0], heap[0][2]) if heap else None
                )

            if turn in (31, 63, 95):
                await database.close()
                database = factory(str(path))
                await database.connect()
            for label, model in heaps.items():
                handle = database.queue(label)
                assert await handle.count() == len(model), (seed, turn, label)
                actual = [item async for item in handle]
                expected = sorted(model)
                assert len(actual) == len(expected)
                for item, (priority, ordinal, data) in zip(
                    actual, expected, strict=True
                ):
                    assert item.priority == priority
                    assert json.dumps(item.data, sort_keys=True) == json.dumps(
                        data, sort_keys=True
                    )
                    assert math.isfinite(item.timestamp)
                    assert item.timestamp == previous_timestamps.setdefault(
                        ordinal, item.timestamp
                    )
    finally:
        await database.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--reference", action="store_true", help="Use the installed Beaver 2.5 release"
    )
    if parser.parse_args().reference:
        from beaver import AsyncBeaverDB
    else:
        from beaver_spike import AsyncBeaverDB

    with TemporaryDirectory() as directory:
        for seed in (17, 71, 2026):
            asyncio.run(verify(AsyncBeaverDB, Path(directory) / f"{seed}.db", seed))
    print(
        "384 queue oracle steps across two named queues and nine database reopens passed"
    )
