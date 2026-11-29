"""Exchange a physical queue file with the installed beaver-db 2.5.0.

Usage:
  queue_python_exchange.py create PATH   write the Rust-client fixture
  queue_python_exchange.py check PATH    read the released-client fixture
"""

import asyncio
import sys
from pathlib import Path

from beaver_spike import AsyncBeaverDB


async def create(path):
    async with AsyncBeaverDB(str(path)) as db:
        queue = db.queue("a")
        await queue.put({"id": "rust"}, -1.5)
        for format in ("json", "jsonl"):
            with path.with_suffix(f".{format}").open("w", encoding="utf-8") as output:
                await queue.dump(output, format=format)
        assert head_fields(await queue.peek()) == ("priority", "timestamp", "data")


def head_fields(item):
    return item._fields


async def check(path):
    async with AsyncBeaverDB(str(path)) as db:
        queue = db.queue("a")
        head = await queue.peek()
        assert head._fields == ("priority", "timestamp", "data")
        assert head.data == {"id": "released"} and head.priority == -2.25
        assert await queue.count() == 2
        for format in ("json", "jsonl"):
            target = db.queue(f"import-{format}")
            with path.with_suffix(f".{format}").open(encoding="utf-8") as source:
                await target.load(source, format=format)
            imported = await target.get(block=False)
            assert imported.data == {"id": "released"}
            assert imported.priority == -2.25
            assert imported.timestamp > 0
            await target.clear()


if __name__ == "__main__":
    mode, target = sys.argv[1], Path(sys.argv[2])
    asyncio.run({"create": create, "check": check}[mode](target))
