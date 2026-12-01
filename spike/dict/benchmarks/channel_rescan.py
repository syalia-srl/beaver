"""Measure the first re-subscribe after an idle backlog.

A hub that keeps its old high-water mark reads every row written while no one
listened and drops them one by one in the dispatch filter. A hub that starts
the next first subscriber at its own registration instant reads only the new
row. Run this against both wheels on the same host and row count::

    python benchmarks/channel_rescan.py OLD.whl 50000
    python benchmarks/channel_rescan.py NEW.whl 50000

The output is one JSON object per run; no hostnames or private paths.
"""

from __future__ import annotations

import asyncio
import hashlib
import json
import sqlite3
import sys
import time
from pathlib import Path
from tempfile import TemporaryDirectory

from beaver_spike import AsyncBeaverDB


async def wait_registered(channel):
    deadline = asyncio.get_running_loop().time() + 10
    while not channel._listener_count:
        if asyncio.get_running_loop().time() > deadline:
            raise AssertionError("subscription did not register")
        await asyncio.sleep(0)


async def one(path: Path, rows: int) -> dict:
    db = AsyncBeaverDB(path)
    await db.connect()
    try:
        channel = db.channel("idle")
        # A first subscription fixes the hub's high-water mark, then leaves.
        generator = channel.listen()
        task = asyncio.create_task(anext(generator))
        await wait_registered(channel)
        task.cancel()
        try:
            await task
        except asyncio.CancelledError:
            pass
        await generator.aclose()

        # Wait so the rows can be newer than the old mark but older than the
        # next subscription's registration instant.
        await asyncio.sleep(0.6)
        base = time.time() - 0.4
        connection = sqlite3.connect(path, timeout=10)
        connection.executemany(
            "INSERT INTO __beaver_pubsub_log__ "
            "(timestamp, channel_name, message_payload) VALUES (?, 'idle', ?)",
            [(base + index * 1e-6, json.dumps(index)) for index in range(rows)],
        )
        connection.commit()
        connection.close()

        generator = channel.listen()
        start = time.perf_counter()
        task = asyncio.create_task(anext(generator))
        await wait_registered(channel)
        await channel.publish("trigger")
        message = await asyncio.wait_for(task, 30)
        elapsed = time.perf_counter() - start
        await generator.aclose()
        return {
            "case": "first_resubscribe",
            "rows": rows,
            "seconds": elapsed,
            "payload": message.payload,
            "count": await channel.count(),
        }
    finally:
        await db.close()


async def main(artifact: Path, rows: int, runs: int) -> None:
    provenance = {
        "case": "provenance",
        "artifact": artifact.name,
        "artifact_sha256": hashlib.sha256(artifact.read_bytes()).hexdigest(),
        "python": sys.version.split()[0],
        "sqlite": sqlite3.sqlite_version,
    }
    print(json.dumps(provenance), flush=True)
    for _ in range(runs):
        with TemporaryDirectory(prefix="channel-rescan-") as directory:
            print(
                json.dumps(await one(Path(directory) / "rescan.db", rows)), flush=True
            )


if __name__ == "__main__":
    artifact = Path(sys.argv[1])
    rows = int(sys.argv[2]) if len(sys.argv) > 2 else 50_000
    runs = int(sys.argv[3]) if len(sys.argv) > 3 else 5
    asyncio.run(main(artifact, rows, runs))
