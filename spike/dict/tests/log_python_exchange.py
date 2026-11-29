"""Exchange log SQLite files and both dump formats between installed clients."""

import asyncio
from importlib.metadata import version
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
from tempfile import TemporaryDirectory

from pydantic import BaseModel


class Item(BaseModel):
    message: str
    number: int


TYPED = Item(message="café 🦫", number=2**200)
ITEMS = [None, {"text": "café\n🦫", "integer": 2**200}, ["list", False, 0], "plain"]
TIMESTAMPS = [1000.0, 1000.25, 1000.5, 2000.0]


async def exchange(client, phase, directory):
    if client == "release":
        from beaver import AsyncBeaverDB

        assert version("beaver-db") == "2.5.0"
    else:
        from beaver_spike import AsyncBeaverDB

        assert version("beaver-dict-spike") == "0.1.0"
    other = "release" if client == "spike" else "spike"
    origin = other if phase == "read-other" else client
    path = directory / f"{origin}.db"
    if phase != "write":
        with sqlite3.connect(path) as sql:
            assert sql.execute("PRAGMA user_version").fetchone() == (1,)
            assert sql.execute("PRAGMA integrity_check").fetchone() == ("ok",)
    async with AsyncBeaverDB(str(path)) as db:
        plain = db.log("plain")
        typed = db.log("typed", model=Item)
        if phase == "write":
            await db.dict("state").set("writer", client)
            for timestamp, item in zip(TIMESTAMPS, ITEMS):
                await plain.log(item, timestamp=timestamp)
            await typed.log(TYPED, timestamp=TIMESTAMPS[0])
            for fmt in ("json", "jsonl"):
                for name, manager in [("plain", plain), ("typed", typed)]:
                    with (directory / f"{client}-{name}.{fmt}").open(
                        "w", encoding="utf-8"
                    ) as fp:
                        await manager.dump(fp, format=fmt)
            return
        assert await db.dict("state").get("writer") == origin
        expected = ITEMS if phase == "read-other" else [*ITEMS, other]
        entries = await plain.range()
        assert [entry.data for entry in entries] == expected, (client, phase, entries)
        assert [entry.timestamp for entry in entries[: len(TIMESTAMPS)]] == TIMESTAMPS
        assert [entry.data for entry in await typed.range()] == [TYPED]
        if phase == "read-other":
            await plain.log(client, timestamp=4000.0)
        for fmt in ("json", "jsonl"):
            for name, model, items in [
                ("plain", None, ITEMS),
                ("typed", Item, [TYPED]),
            ]:
                target = db.log(f"{client}-{name}-{fmt}", model=model)
                with (directory / f"{origin}-{name}.{fmt}").open(
                    encoding="utf-8"
                ) as fp:
                    await target.load(fp, format=fmt, strategy="overwrite")
                assert [entry.data for entry in await target.range()] == items
                assert [
                    entry.timestamp for entry in await target.range()
                ] == TIMESTAMPS[: len(items)]


if __name__ == "__main__":
    if len(sys.argv) == 4:
        client, phase, directory = sys.argv[1:]
        asyncio.run(exchange(client, phase, Path(directory)))
    else:
        (release_python,) = sys.argv[1:]
        with TemporaryDirectory() as directory:
            for phase in ("write", "read-other", "reopen"):
                for client, python in [
                    ("spike", sys.executable),
                    ("release", release_python),
                ]:
                    subprocess.run(
                        [python, os.path.abspath(__file__), client, phase, directory],
                        check=True,
                    )
        print(
            "2 cross-client SQLite log reads and writes, 2 producer reopens, "
            "8 cross-client dump imports, 8 same-client dump imports passed"
        )
