"""Independent physical SQLite witness using the installed release."""

import asyncio
import sqlite3
from io import StringIO
import sys
from importlib.metadata import version
from pathlib import Path

from beaver import AsyncBeaverDB
from pydantic import BaseModel


class Record(BaseModel):
    id: str


async def run(mode, path):
    assert version("beaver-db") == "2.5.0"
    assert (mode == "create") == (not path.exists())
    async with AsyncBeaverDB(str(path)) as db:
        q = db.queue("a")
        if mode == "create":
            await q.put(Record(id="released"), -2.25)
            await q.put("second", True)
            for format in ("json", "jsonl"):
                with path.with_suffix(f".{format}").open("w") as output:
                    await q.dump(output, format=format)
            for credential in ("password", "secret"):
                try:
                    db.queue("credentials", **{credential: "fixture"})
                except TypeError:
                    pass
                else:
                    raise AssertionError("found an unexpected queue credential")
            unusual = db.queue("unusual", model=Record)
            await unusual.put({"id": "coerced"}, "1.25")
            assert (await unusual.peek()).data == Record(id="coerced")
            await unusual.clear()
            raw_json = db.queue("raw")
            await raw_json.put(float("nan"), float("inf"))
            output = StringIO()
            await raw_json.dump(output, format="jsonl")
            assert '"priority": Infinity' in output.getvalue()
            assert '"data": NaN' in output.getvalue()
            await raw_json.clear()
        else:
            head = await q.peek()
            assert head._fields == ("priority", "timestamp", "data")
            assert head.data == {"id": "rust"} and head.priority == -1.5
            assert await q.count() == (1 if mode == "check_rust" else 2)
            if mode == "check_rust":
                await q.put(Record(id="released"), "-2.25")
                for format in ("json", "jsonl"):
                    target = db.queue(f"import-{format}")
                    with path.with_suffix(f".{format}").open() as source:
                        await target.load(source, format=format)
                    imported = await target.get(block=False)
                    assert imported.data == {"id": "rust"} and imported.priority == -1.5
                    assert imported.timestamp > 0
                    await target.clear()
    with sqlite3.connect(path) as raw:
        cols = raw.execute("PRAGMA table_info('__beaver_priority_queues__')").fetchall()
        assert [row[1:4] + row[5:] for row in cols] == [
            ("queue_name", "TEXT", 1, 0),
            ("priority", "REAL", 1, 0),
            ("timestamp", "REAL", 1, 0),
            ("data", "TEXT", 1, 0),
        ]
        index = raw.execute("PRAGMA index_xinfo('idx_priority_queue_order')").fetchall()
        assert [(row[2], row[3], row[4], row[5]) for row in index] == [
            ("queue_name", 0, "BINARY", 1),
            ("priority", 0, "BINARY", 1),
            ("timestamp", 0, "BINARY", 1),
            (None, 0, "BINARY", 0),
        ]
        rows = raw.execute(
            "SELECT rowid, priority, timestamp, data FROM __beaver_priority_queues__"
        ).fetchall()
        assert all(rowid > 0 and timestamp > 0 for rowid, _, timestamp, _ in rows)
        if mode == "create":
            assert [row[3] for row in rows] == ['{"id":"released"}', '"second"']


asyncio.run(run(sys.argv[1], Path(sys.argv[2])))
