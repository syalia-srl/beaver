"""Exercise the installed Beaver 2.5 distribution in an isolated interpreter."""

import asyncio
from datetime import datetime, timezone
from importlib.metadata import version
from pathlib import Path
import sqlite3
import sys

from beaver import AsyncBeaverDB
from pydantic import BaseModel


class Message(BaseModel):
    body: str
    number: int
    time: datetime


MESSAGE = Message(
    body="café 🦫", number=2**127, time=datetime(2025, 1, 2, tzinfo=timezone.utc)
)
VALUE = {
    "unicode": "café 🦫",
    "integer": 2**128 - 1,
    "$serde_json::private::Number": "literal",
}
ITEMS = [None, VALUE, VALUE, [True, "line\nbreak"]]


async def main():
    phase, python_db, rust_db, directory = sys.argv[1:]
    assert version("beaver-db") == "2.5.0"
    directory = Path(directory)
    if phase == "write":
        async with AsyncBeaverDB(python_db) as db:
            await db.dict("shared").set("origin", "python")
            values = db.list("shared")
            for value in ITEMS:
                await values.push(value)
            await db.list("typed", model=Message).push(MESSAGE)
            for name in ("shared", "typed"):
                for fmt in ("json", "jsonl"):
                    source = db.list(name, model=Message if name == "typed" else None)
                    with (directory / f"python-{name}.{fmt}").open(
                        "w", encoding="utf-8"
                    ) as fp:
                        await source.dump(fp, format=fmt)
    else:
        # Check the file Rust created before Python's additive initialization runs.
        with sqlite3.connect(rust_db) as sql:
            assert sql.execute("PRAGMA user_version").fetchone() == (1,)
            assert sql.execute("PRAGMA integrity_check").fetchone() == ("ok",)
            assert sql.execute(
                "SELECT name, type, pk FROM pragma_table_info('__beaver_lists__')"
            ).fetchall() == [
                ("list_name", "TEXT", 1),
                ("item_order", "TEXT", 2),
                ("item_value", "TEXT", 0),
            ]
        async with AsyncBeaverDB(python_db) as db:
            assert await db.dict("shared").get("origin") == "python"
            values = db.list("shared")
            assert [value async for value in values] == [
                None,
                "middle",
                *ITEMS[1:],
                "rust",
            ]
            assert await values.pop() == "rust"
            await values.prepend("python again")
        async with AsyncBeaverDB(rust_db) as db:
            assert await db.dict("shared").get("origin") == "rust"
            assert [value async for value in db.list("shared")] == ITEMS
            assert await db.list("typed", model=Message).get(0) == MESSAGE
            for name in ("shared", "typed"):
                for fmt in ("json", "jsonl"):
                    model = Message if name == "typed" else None
                    target = db.list(f"{name}-{fmt}", model=model)
                    with (directory / f"rust-{name}.{fmt}").open(
                        encoding="utf-8"
                    ) as fp:
                        await target.load(fp, format=fmt, strategy="overwrite")
                    assert [value async for value in target] == (
                        [MESSAGE] if model else ITEMS
                    )
            await db.list("shared").push("python append")


asyncio.run(main())
