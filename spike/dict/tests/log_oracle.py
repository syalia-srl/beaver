"""Compare log ordering, collisions, pagination and indexed filters with an in-memory model."""

import argparse
import asyncio
import random
from io import StringIO
from pathlib import Path
from tempfile import TemporaryDirectory


async def verify_call_contract(factory, q):
    database = factory(":memory:")
    await database.connect()
    try:
        log = database.log("source", None, ["kind"])
        await log.log({"kind": "a"}, 1.25)
        async with log.batched() as batch:
            batch.log(data={"kind": "b"}, timestamp=2.25)
        assert await log.reindex(fields=None) == 2
        (index,) = await log.indexes()
        assert (index.field, index.declared, index.complete, index.rows) == (
            "kind",
            True,
            True,
            2,
        )
        where = [q("kind") == "a"]
        plan = await log.explain(where=where)
        assert plan.indexed == ["kind"] and plan.scanned == []
        assert isinstance(plan.estimated_rows, int)
        (row,) = await log.range(None, None, None, where, "DESC", None)
        timestamp, data = row
        assert (row.timestamp, row.data) == (timestamp, data) == (1.25, {"kind": "a"})
        envelope = await log.dump()
        assert envelope["metadata"]["count"] == 2
        stream = StringIO()
        await log.dump(stream, "jsonl", 2)
        stream.seek(0)
        replica = database.log(name="target", model=None, indexed=None)
        await replica.load(stream, "jsonl", "overwrite")
        assert await replica.range() == await log.range()
        await replica.clear()
        assert await replica.count() == 0
    finally:
        await database.close()


async def verify(factory, q, path, seed):
    randomizer = random.Random(seed)
    database = factory(str(path))
    await database.connect()
    series = {"events": {}, "other": {}}
    try:
        for step in range(96):
            name = randomizer.choice(tuple(series))
            data = series[name]
            log = database.log(name, indexed=["meta.rank"])
            action = randomizer.choice(
                ("write", "write", "write", "batch", "reindex", "abort")
            )
            timestamp = randomizer.randrange(1, 17) + 0.25
            payload = {"id": step, "meta": {"rank": step % 4}, "tag": "café"}
            if action == "write":
                await log.log(payload, timestamp=timestamp)
                while timestamp in data:
                    timestamp += 1e-6
                data[timestamp] = payload
            elif action == "batch":
                last = max(data, default=0.0)
                async with log.batched() as batch:
                    for ordinal in range(2):
                        value = dict(payload, ordinal=ordinal)
                        batch.log(value, timestamp=timestamp)
                        last = timestamp if timestamp > last else last + 1e-6
                        data[last] = value
            elif action == "abort":
                try:
                    async with log.batched() as batch:
                        batch.log(payload, timestamp=timestamp)
                        raise RuntimeError("abort the batch")
                except RuntimeError as error:
                    assert str(error) == "abort the batch"
            else:
                assert await log.reindex() == len(data)
                indexes = {index.field: index for index in await log.indexes()}
                assert indexes["meta.rank"].complete and indexes[
                    "meta.rank"
                ].rows == len(data)

            if step in (31, 63, 95):
                await database.close()
                database = factory(str(path))
                await database.connect()
            for label, model in series.items():
                handle = database.log(label, indexed=["meta.rank"])
                expected = sorted(model.items())
                assert await handle.count() == len(expected)
                assert [(r.timestamp, r.data) for r in await handle.range()] == expected
                start, end = sorted(randomizer.sample(range(1, 19), 2))
                offset = randomizer.randrange(3)
                limit = randomizer.randrange(5)
                rank = randomizer.randrange(4)
                window = [
                    (ts, v)
                    for ts, v in reversed(expected)
                    if start <= ts <= end and v["meta"]["rank"] >= rank
                ]
                rows = await handle.range(
                    start=start,
                    end=end,
                    order="DESC",
                    offset=offset,
                    limit=limit,
                    where=[q("meta.rank") >= rank],
                )
                assert [(r.timestamp, r.data) for r in rows] == window[
                    offset : offset + limit
                ], (seed, step, label, rank)
    finally:
        await database.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--reference", action="store_true", help="Use the installed Beaver 2.5 release"
    )
    if parser.parse_args().reference:
        from beaver import AsyncBeaverDB, q
    else:
        from beaver_spike import AsyncBeaverDB, q
    asyncio.run(verify_call_contract(AsyncBeaverDB, q))
    with TemporaryDirectory() as tmp:
        for seed in (7, 31, 2026):
            asyncio.run(verify(AsyncBeaverDB, q, Path(tmp) / f"{seed}.db", seed))
    print("288 log oracle steps across two named logs and nine database reopens passed")
