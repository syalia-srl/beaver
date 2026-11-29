"""Reference side of the Rust engine exchange test."""

import asyncio
from importlib.metadata import version
from pathlib import Path
import sys

from beaver import AsyncBeaverDB


async def main():
    phase, path, dump = sys.argv[1:]
    assert version("beaver-db") == "2.5.0"
    async with AsyncBeaverDB(path) as db:
        secret = "test-🔑"
        original = {
            "unicode": "café",
            "integer": (1 << 128) - 1,
            "nested": {"$serde_json::private::Number": "42"},
        }
        source = db.dict("python", secret=secret)
        if phase == "write":
            await source.set("python", original)
            for format in ("json", "jsonl"):
                with (
                    Path(dump)
                    .with_suffix(f".{format}")
                    .open("w", encoding="utf-8") as output
                ):
                    await source.dump(output, format=format)
        else:
            assert await source.get("rust") == {
                "value": 42,
                "nested": {"$serde_json::private::Number": "42", "second": 7},
            }
            rust = db.dict("rust", secret=secret)
            assert await rust.get("python") == original
            for format in ("json", "jsonl"):
                destination = db.dict(f"from-{format}")
                with (
                    Path(dump)
                    .with_suffix(f".{format}")
                    .open(encoding="utf-8") as input_file
                ):
                    await destination.load(input_file, format=format)
                assert await destination.get("python") == original


asyncio.run(main())
