"""Build a real Beaver 2.5 archive with one legacy sketch.

Run with the installed 2.5 interpreter. `tests/readonly.rs` reopens the file
read-only and checks that the bare 2.5 sketch payload is read through the old
hash instead of being reported as an absent 3.0 sketch.
"""

import asyncio
import sys

from beaver import AsyncBeaverDB


async def main(path: str) -> None:
    db = await AsyncBeaverDB(path).connect()
    try:
        await db.dict("legacy").set("k", {"n": 1})
        await db.sketch("seen", capacity=1000, error_rate=0.01).add("member")
        await db.sketch("seen").flush()
    finally:
        await db.close()


asyncio.run(main(sys.argv[1]))
