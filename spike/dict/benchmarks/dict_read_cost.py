"""Isolate the installed dictionary wrapper and asyncio bridge costs."""

import argparse
import asyncio
import json
import math
import sqlite3
import tempfile
import time
from pathlib import Path

from beaver_spike import AsyncBeaverDB


async def measure(directory, count):
    expected = {"alive": True}
    stages = ("sqlite", "loop-future", "native-handle", "public", "public-ttl")
    with tempfile.TemporaryDirectory(dir=directory) as tmp:
        path = str(Path(tmp) / "reads.db")
        with sqlite3.connect(path) as sql:
            async with AsyncBeaverDB(path, pragma_synchronous=True) as db:
                manager = db.dict("bench")
                await manager.set("sentinel", expected)
                await manager.set("ttl", expected, ttl_seconds=3600)
                assert await db.synchronous() == 2
                assert sql.execute("PRAGMA journal_mode").fetchone() == ("wal",)
                sql.execute("PRAGMA synchronous=FULL")
                native = await manager._handle()
                loop = asyncio.get_running_loop()
                for repeat in range(1, 5):
                    for stage in stages[:: 1 if repeat % 2 else -1]:
                        samples, creation = [], []
                        started = time.perf_counter_ns()
                        for _ in range(count):
                            start = time.perf_counter_ns()
                            if stage == "sqlite":
                                raw = sql.execute(
                                    "SELECT value FROM __beaver_dicts__ WHERE dict_name='bench' AND key=?",
                                    ("sentinel",),
                                ).fetchone()[0]
                                result = json.loads(raw)
                            elif stage == "loop-future":
                                future = loop.create_future()
                                creation.append(time.perf_counter_ns() - start)
                                loop.call_soon(future.set_result, expected)
                                result = await future
                            elif stage == "native-handle":
                                future = native.get("sentinel")
                                creation.append(time.perf_counter_ns() - start)
                                result = json.loads(await future)
                            else:
                                result = await manager.get(
                                    "ttl" if stage == "public-ttl" else "sentinel"
                                )
                            assert result == expected
                            samples.append(time.perf_counter_ns() - start)
                        seconds = (time.perf_counter_ns() - started) / 1e9
                        print(
                            json.dumps(
                                dict(
                                    repeat=repeat,
                                    stage=stage,
                                    ops_s=count / seconds,
                                    seconds=seconds,
                                    count=count,
                                    latency_ns=percentiles(samples),
                                    create_ns=(
                                        percentiles(creation) if creation else None
                                    ),
                                    sqlite=sqlite3.sqlite_version,
                                    synchronous=2,
                                    journal="wal",
                                )
                            ),
                            flush=True,
                        )


def percentiles(values):
    values = sorted(values)
    return {f"p{p}": values[math.ceil(p * len(values) / 100) - 1] for p in (50, 95, 99)}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--operations", type=int, default=2000)
    args = parser.parse_args()
    if args.operations < 1:
        parser.error("--operations must be positive")
    asyncio.run(measure(args.directory, args.operations))
