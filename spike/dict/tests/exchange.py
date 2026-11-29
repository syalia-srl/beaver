"""Run with the spike interpreter and a separate Beaver 2.5 Python executable."""

import asyncio
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path


async def phase(package, path, previous, following):
    if package == "reference":
        from beaver import AsyncBeaverDB
    else:
        from beaver_spike import AsyncBeaverDB
    db = AsyncBeaverDB(path)
    await db.connect()
    try:
        d = db.dict("shared")
        async with db.transaction():
            assert await d.fetch("value") == previous
            await d.set("value", following)
    finally:
        await db.close()


if len(sys.argv) == 2:
    with tempfile.TemporaryDirectory() as directory:
        path = str(Path(directory) / "exchange.db")
        reference = sys.argv[1]
        for python, package, before, after in [
            (reference, "reference", "", "first"),
            (sys.executable, "spike", "first", "second"),
            (reference, "reference", "second", "third"),
            (sys.executable, "spike", "third", "fourth"),
        ]:
            subprocess.run([python, __file__, package, path, before, after], check=True)
        with sqlite3.connect(path) as connection:
            assert connection.execute("pragma integrity_check").fetchone() == ("ok",)
        print("4 alternating opens, commits and integrity_check passed")
else:
    _, package, path, before, after = sys.argv
    asyncio.run(phase(package, path, before or None, after))
