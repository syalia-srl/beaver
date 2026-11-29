"""Exchange SQLite files and both dump formats between installed Python clients."""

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
ITEMS = [None, [False, 0, "0"], {"text": "café\n🦫", "integer": 2**200}] * 2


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
        plain = db.list("plain")
        typed = db.list("typed", model=Item)
        if phase == "write":
            await db.dict("state").set("writer", client)
            for item in ITEMS:
                await plain.push(item)
            await typed.push(TYPED)
            for fmt in ("json", "jsonl"):
                for name, manager in [("plain", plain), ("typed", typed)]:
                    with (directory / f"{client}-{name}.{fmt}").open(
                        "w", encoding="utf-8"
                    ) as fp:
                        await manager.dump(fp, format=fmt)
            return
        assert await db.dict("state").get("writer") == origin
        expected = ITEMS if phase == "read-other" else [*ITEMS, other]
        assert [item async for item in plain] == expected
        assert [item async for item in typed] == [TYPED]
        if phase == "read-other":
            await plain.push(client)
        for fmt in ("json", "jsonl"):
            for name, model, items in [
                ("plain", None, ITEMS),
                ("typed", Item, [TYPED]),
            ]:
                target = db.list(f"{client}-{name}-{fmt}", model=model)
                with (directory / f"{origin}-{name}.{fmt}").open(
                    encoding="utf-8"
                ) as fp:
                    await target.load(fp, format=fmt, strategy="overwrite")
                assert [item async for item in target] == items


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
            "2 cross-client SQLite reads and writes, 2 producer reopens, 8 cross-client dump imports, 8 same-client dump imports passed"
        )
