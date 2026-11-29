"""Check that an indexed query sees records committed by an unindexed 2.5 writer."""

import argparse
import asyncio
from pathlib import Path
import sys
from tempfile import TemporaryDirectory


async def append_legacy(path):
    from beaver import AsyncBeaverDB

    async with AsyncBeaverDB(str(path)) as db:
        await db.log("events").log({"kind": "match", "id": 2}, timestamp=2.25)


async def check(reference, use_reference_reader):
    if use_reference_reader:
        from beaver import AsyncBeaverDB, q
    else:
        from beaver_spike import AsyncBeaverDB, q

    async def ids(handle, **options):
        return [entry.data["id"] for entry in await handle.range(**options)]

    with TemporaryDirectory() as directory:
        path = Path(directory) / "logs.db"
        async with AsyncBeaverDB(str(path)) as db:
            log = db.log("events", indexed=["kind"])
            await log.log({"kind": "match", "id": 1}, timestamp=1.25)
            assert await log.reindex() == 1
            assert (await log.explain([q("kind") == "match"])).indexed == ["kind"]
            proc = await asyncio.create_subprocess_exec(
                reference, "-I", str(Path(__file__).resolve()), "--append", str(path)
            )
            assert await asyncio.wait_for(proc.wait(), 30) == 0
            assert await ids(log) == [1, 2]
            warm = await ids(log, where=[q("kind") == "match"])
        async with AsyncBeaverDB(str(path)) as db:
            cold = await ids(
                db.log("events", indexed=["kind"]), where=[q("kind") == "match"]
            )
        assert warm == cold == [1, 2], (warm, cold)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--reference",
        default=sys.executable,
        help="Interpreter with Beaver 2.5 installed",
    )
    parser.add_argument("--reference-reader", action="store_true")
    parser.add_argument("--append", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.append is not None:
        asyncio.run(append_legacy(args.append))
    else:
        asyncio.run(check(args.reference, args.reference_reader))
        print(
            "2 matching log records visible to both warm and reopened indexed readers"
        )
