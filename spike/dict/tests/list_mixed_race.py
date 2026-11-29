"""Use independent installed Python and Rust clients as simultaneous writers and consumers."""

import asyncio
import json
import sqlite3
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

from beaver_spike import AsyncBeaverDB


async def worker(path, role, owner, count):
    async with AsyncBeaverDB(path) as db:
        records = db.list("racing clients")
        print("ready", flush=True)
        assert sys.stdin.readline().strip() == "start"
        removed = []
        for ordinal in range(count):
            if role == "push":
                await records.push([owner, ordinal])
            else:
                row = await records.deque()
                assert row is not None
                removed.append(row)
        print(json.dumps(removed))


async def trial(native, path, n):
    async def phase(role):
        workers = []
        try:
            for i in range(4):
                cmd = (
                    [str(native)]
                    if i % 2 == 0
                    else [sys.executable, __file__, "worker"]
                )
                workers.append(
                    await asyncio.create_subprocess_exec(
                        *cmd,
                        str(path),
                        role,
                        str(i),
                        str(n),
                        stdin=asyncio.subprocess.PIPE,
                        stdout=asyncio.subprocess.PIPE,
                    )
                )
            ready = await asyncio.wait_for(
                asyncio.gather(*(p.stdout.readline() for p in workers)), 30
            )
            assert ready == [b"ready\n"] * len(workers), ready
            # Release all clients before awaiting any result.
            for p in workers:
                p.stdin.write(b"start\n")
                p.stdin.close()
            output = await asyncio.wait_for(
                asyncio.gather(*(p.stdout.read() for p in workers)), 60
            )
            assert await asyncio.gather(*(p.wait() for p in workers)) == [0] * len(
                workers
            )
            return [tuple(row) for data in output for row in json.loads(data)]
        finally:
            for p in workers:
                if p.returncode is None:
                    p.kill()
                    await p.wait()

    await phase("push")
    expected = {(str(i), j) for i in range(4) for j in range(n)}
    async with AsyncBeaverDB(str(path)) as db:
        persisted = [tuple(row) async for row in db.list("racing clients")]
        assert len(persisted) == len(expected) and set(persisted) == expected
        for i in range(4):
            assert [j for owner, j in persisted if owner == str(i)] == list(range(n))
    removed = await phase("deque")
    assert len(removed) == len(expected) and set(removed) == expected
    async with AsyncBeaverDB(str(path)) as db:
        assert await db.list("racing clients").count() == 0
    with sqlite3.connect(path) as connection:
        assert connection.execute("pragma integrity_check").fetchone() == ("ok",)
    print(
        f"{len(expected)} ordered appends and {len(removed)} unique removals across four Rust/Python processes"
    )


if __name__ == "__main__":
    if sys.argv[1] == "worker":
        asyncio.run(worker(*sys.argv[2:5], int(sys.argv[5])))
    else:
        with TemporaryDirectory() as tmp:
            asyncio.run(trial(Path(sys.argv[1]).resolve(), Path(tmp) / "mixed.db", 80))
