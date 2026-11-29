"""Released Beaver 2.5 witness for the Rust log slice.

Called by ``tests/log.rs`` with the phase, database path and dump path.
"""

import asyncio
import json
import sys

from beaver import AsyncBeaverDB
from beaver.queries import q


async def write(path, dump):
    async with AsyncBeaverDB(path) as db:
        log = db.log("audit", indexed=["actor", "duration"])
        await log.log({"actor": "reader", "duration": 900}, timestamp=1000.0)
        await log.log({"actor": "reader", "duration": 2000}, timestamp=1000.5)
        await log.log({"actor": "writer", "duration": 50}, timestamp=1000.5)
        await log.reindex()
        assert await log.count() == 3
        with open(dump, "w", encoding="utf-8") as fp:
            await log.dump(fp)
        with open(dump.replace(".json", ".jsonl"), "w", encoding="utf-8") as fp:
            await log.dump(fp, format="jsonl")


async def read(path, dump):
    async with AsyncBeaverDB(path) as db:
        log = db.log("audit", indexed=["actor", "duration"])
        entries = await log.range()
        assert len(entries) == 4, entries
        timestamps = [entry.timestamp for entry in entries]
        assert timestamps == sorted(timestamps)
        assert len(set(timestamps)) == 4
        assert timestamps[0] == 1000.0
        assert timestamps[1] == 1000.25
        assert timestamps[2] == 1000.5
        assert timestamps[3] > 1000.5
        rust = [entry for entry in entries if entry.data.get("actor") == "rust"]
        assert len(rust) == 1

        indexed = await log.range(where=[q().actor == "rust"])
        assert len(indexed) == 1, indexed
        assert indexed[0].data["note"] == "from rust"

        for extension, fmt in ((".rust.json", "json"), (".rust.jsonl", "jsonl")):
            target = db.log("rust_" + fmt, indexed=["actor"])
            with open(dump.replace(".json", extension), encoding="utf-8") as fp:
                await target.load(fp, format=fmt, strategy="overwrite")
            assert await target.count() == 4
            rows = await target.range()
            assert [row.timestamp for row in rows] == timestamps
            assert rows[1].data["actor"] == "rust"

        python_json = db.log("python_json")
        with open(dump, encoding="utf-8") as fp:
            await python_json.load(fp, format="json", strategy="overwrite")
        assert await python_json.count() == 3
        python_jsonl = db.log("python_jsonl")
        with open(dump.replace(".json", ".jsonl"), encoding="utf-8") as fp:
            await python_jsonl.load(fp, format="jsonl", strategy="overwrite")
        assert await python_jsonl.count() == 3
        assert (await python_jsonl.range())[0].timestamp == 1000.0


def main():
    phase, path, dump = sys.argv[1:4]
    if phase == "write":
        asyncio.run(write(path, dump))
    elif phase == "read":
        asyncio.run(read(path, dump))
    else:
        raise SystemExit(f"unknown phase {phase!r}")


if __name__ == "__main__":
    main()
