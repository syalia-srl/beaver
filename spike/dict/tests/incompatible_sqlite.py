"""Run this suite against an installed wheel with two SQLite images."""

import asyncio
import sqlite3
from contextlib import closing

import pytest

from beaver_spike import AsyncBeaverDB


@pytest.mark.parametrize("existing", [False, True])
def test_file_open_fails_before_touching_database(tmp_path, existing):
    path = tmp_path / "protected.db"
    # Keep a stdlib connection open and hold a write lock when there is user
    # data. A rejected Beaver open must leave the file and sidecars untouched.
    with closing(sqlite3.connect(path if existing else ":memory:")) as sql:
        sql.execute("CREATE TABLE witness (value TEXT)")
        sql.execute("INSERT INTO witness VALUES ('committed')")
        sql.commit()
        sql.execute("BEGIN IMMEDIATE")
        before = {p.name: p.read_bytes() for p in tmp_path.iterdir()}

        async def attempt():
            with pytest.raises(RuntimeError, match="must share one SQLite library"):
                await AsyncBeaverDB(path).connect()

        asyncio.run(attempt())
        assert {p.name: p.read_bytes() for p in tmp_path.iterdir()} == before
        assert sql.execute("SELECT * FROM witness").fetchall() == [("committed",)]
        assert sql.in_transaction
        sql.rollback()
        assert sql.execute("PRAGMA integrity_check").fetchone() == ("ok",)


def test_memory_still_supports_both_collections():
    async def exercise():
        async with AsyncBeaverDB(":memory:") as db:
            async with db.transaction():
                await db.dict("d").set("k", 42)
                await db.list("l").push(17)
                await db.log("events").log({"id": 1}, timestamp=1.25)
            assert await db.dict("d").get("k") == 42
            assert await db.list("l").get(0) == 17
            (entry,) = await db.log("events").range()
            assert (entry.timestamp, entry.data) == (1.25, {"id": 1})

    asyncio.run(exercise())
