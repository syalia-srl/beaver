import asyncio
import io
import os
import sqlite3
import subprocess
import sys
import threading
from datetime import datetime
from pathlib import Path

import pytest
from pydantic import BaseModel, ValidationError

from beaver_spike import (
    AsyncBeaverDB,
    SessionClosedError,
    SnapshotConflictError,
    TransactionTimeoutError,
)

pytestmark = pytest.mark.asyncio


class Item(BaseModel):
    number: int


async def values(manager):
    return [value async for value in manager]


async def test_indices_batches_snapshot_and_reopen(tmp_path):
    db = AsyncBeaverDB(tmp_path / "list.db")
    with pytest.raises(TypeError):
        db.list(None)
    records = db.list("rows")
    with pytest.raises(SessionClosedError):
        await records.count()
    await db.connect()
    async with records.batched():
        pass
    batch = records.batched()
    with pytest.raises(RuntimeError, match="discard"):
        async with batch:
            batch.push("discard")
            raise RuntimeError("discard")
    async with batch:
        batch.push(7)
        batch.prepend(False)
        batch.prepend({"b": 1, "a": [None]})
    assert await records.contains({"a": [None], "b": 1})
    assert not await records.contains(0)
    await records.push(None)
    await records.prepend("head")
    await records.insert(-(10**100), "first")
    await records.insert(10**100, "last")
    assert await records.get(-1) == "last"
    assert await records.get(slice(-2, None, 1)) == [None, "last"]
    assert await records.get(slice(None, -100)) == []
    with pytest.raises(ValueError):
        await records.get(slice(None, None, 0))
    with pytest.raises(ValueError):
        await records.get(slice(None, None, -1))
    with pytest.raises(TypeError):
        await records.get("0")
    with pytest.raises(IndexError):
        await records.get(10**100)
    with pytest.raises(IndexError):
        await records.set(-(10**100), 4)
    with pytest.raises(IndexError):
        await records.delete(10**100)
    await records.set(-1, "tail")
    await records.delete(-2)
    assert await records.pop() == "tail"
    assert await records.deque() == "first"
    iterator = aiter(records)
    assert await anext(iterator) == "head"
    await records.clear()
    assert await records.deque() is None
    assert await records.pop() is None
    await records.push(None)
    assert await records.pop() is None
    assert await records.count() == 0
    await db.close()
    assert [value async for value in iterator] == [{"a": [None], "b": 1}, False, 7]
    async with db:
        assert await records.count() == 0


@pytest.mark.parametrize("fmt", ["json", "jsonl"])
async def test_dump_load_and_staging(tmp_path, fmt):
    number = 2**200
    async with AsyncBeaverDB(tmp_path / "list.db") as db:
        records = db.list("rows")
        typed = db.list("rows", model=Item)
        await typed.push(Item(number=number))
        await typed.push({"number": 7})
        assert await typed.get(0) == Item(number=number)
        assert await typed.get(slice(None)) == [Item(number=number), Item(number=7)]
        assert await values(typed) == [Item(number=number), Item(number=7)]
        fp = io.StringIO()
        assert await typed.dump(fp, fmt, indent=4) is None
        target = db.list("typed target", model=Item)
        await target.load(io.StringIO(fp.getvalue()), fmt)
        assert await values(target) == await values(typed)
        assert await target.deque() == Item(number=number)
        assert await target.pop() == Item(number=7)
        assert await target.pop() is None
        file = tmp_path / "values"
        await typed.dump_file(file, fmt)
        await records.dump_file(file, fmt)
        await target.load(io.BytesIO(file.read_bytes()), fmt, "append")
        plain = io.StringIO()
        await records.dump(plain, fmt)
        await records.load(io.StringIO(plain.getvalue()), fmt, "append")
        assert await values(records) == [{"number": number}, {"number": 7}] * 2
        assert await values(target) == [Item(number=number), Item(number=7)]
        dump = await records.dump()
        assert dump["metadata"]["name"] == "rows"
        assert dump["metadata"]["count"] == 4
        assert (
            datetime.fromisoformat(dump["metadata"]["dump_date"])
            .utcoffset()
            .total_seconds()
            == 0
        )
        assert (await typed.dump())["items"] == dump["items"]
        await records.push("invalid")
        before = file.read_bytes()
        with pytest.raises(ValidationError):
            await typed.dump_file(file, fmt)
        assert file.read_bytes() == before
        untouched = io.StringIO("untouched")
        with pytest.raises(ValidationError):
            await typed.dump(untouched, fmt)
        assert untouched.getvalue() == "untouched"
        with pytest.raises(OSError):
            await records.dump_file(tmp_path / "missing" / "dump", fmt)


class BrokenInput:
    def read(self, size):
        raise PermissionError("stream unavailable")


class BrokenOutput:
    def write(self, value):
        raise OSError("sink unavailable")


async def test_failed_mutations_and_mixed_transactions(tmp_path):
    async with AsyncBeaverDB(tmp_path / "list.db") as db:
        records = db.list("rows")
        typed = db.list("rows", model=Item)
        dictionary = db.dict("state")
        await records.push({"number": 3})
        async with db.transaction():
            await records.prepend("bad head")
            async with db.transaction():
                await records.push("bad tail")
                await dictionary.set("pending", {"value": 1})
                for remove in (typed.pop, typed.deque):
                    with pytest.raises(ValidationError):
                        await remove()
                for fmt, data in [
                    ("json", '{"items":[{"number":4},null]}'),
                    ("jsonl", '{"number":4}\nnull\n'),
                ]:
                    for strategy in ("overwrite", "append"):
                        with pytest.raises(ValidationError):
                            await typed.load(io.StringIO(data), fmt, strategy)
                with pytest.raises(ValidationError):
                    async with typed.batched() as batch:
                        batch.push({"number": 4})
                        batch.prepend(None)
                for data in (
                    '{"items":[1],"items":[]}',
                    "{}",
                    '{"items":[{"k":0,"k":1}]}',
                ):
                    with pytest.raises(ValueError):
                        await records.load(io.StringIO(data))
                for data in ('{ "x": 1 }\nNaN', "1\n{"):
                    with pytest.raises(ValueError):
                        await records.load(io.StringIO(data), "jsonl", "append")
                with pytest.raises(PermissionError, match="stream unavailable"):
                    await records.load(BrokenInput(), "jsonl")
                with pytest.raises(OSError, match="sink unavailable"):
                    await records.dump(BrokenOutput(), "jsonl")
                assert (await records.dump())["items"] == [
                    "bad head",
                    {"number": 3},
                    "bad tail",
                ]
        assert await values(records) == ["bad head", {"number": 3}, "bad tail"]
        assert await dictionary.get("pending") == {"value": 1}
        with pytest.raises(RuntimeError, match="rollback"):
            async with db.transaction():
                await records.clear()
                await dictionary.clear()
                raise RuntimeError("rollback")
        assert await records.count() == 3
        assert await dictionary.count() == 1
        with pytest.raises(ValueError, match="requires fp"):
            await records.dump(format="jsonl")
        with pytest.raises(ValueError, match="format"):
            await records.dump(io.StringIO(), "invalid")
        with pytest.raises(ValueError, match="strategy"):
            await records.load(io.StringIO(), strategy="invalid")
        with pytest.raises(ValueError, match="format"):
            await records.load(io.StringIO(), format="invalid")
        with pytest.raises(ValueError):
            await records.push(float("nan"))
        with pytest.raises(ValueError):
            await records.push({1: "number", "1": "string"})
        with pytest.raises(ValueError):
            await typed.push({1: "number", "1": "string", "number": 1})
        with pytest.raises(ValueError):
            await typed.load(io.StringIO('{"number":1,"number":2}'), "jsonl")
        assert await records.count() == 3


async def test_deferred_snapshot_conflict_preserves_other_writer(tmp_path):
    path = tmp_path / "list.db"
    async with AsyncBeaverDB(path) as first, AsyncBeaverDB(path) as second:
        typed = first.list("shared", model=Item)
        source = second.list("shared")
        await source.push({"number": 0})
        async with first.transaction(write=False):
            assert await typed.count() == 1
            await source.push({"number": 1})
            with pytest.raises(SnapshotConflictError):
                await typed.pop()
            assert await typed.get(-1) == Item(number=0)
        assert await values(source) == [{"number": 0}, {"number": 1}]


async def test_canceled_reader_refuses_another_callback():
    from beaver_spike._streams import _ImportReader

    reader = _ImportReader(BrokenInput())
    reader.canceled = True
    with pytest.raises(OSError, match="import canceled"):
        reader.read(1)


class BlockedInput:
    def __init__(self, loop, entered):
        self.loop = loop
        self.entered = entered
        self.release = threading.Event()
        self.finished = threading.Event()

    def read(self, size):
        self.loop.call_soon_threadsafe(self.entered.set)
        try:
            assert self.release.wait(10)
            return '{"number":1}\n'
        finally:
            self.finished.set()


@pytest.mark.parametrize("typed", [False, True])
async def test_canceled_stream_keeps_old_state(tmp_path, typed):
    path = tmp_path / "list.db"
    async with AsyncBeaverDB(path) as db:
        original = db.list("rows")
        await original.push({"number": 0})
        records = db.list("rows", model=Item if typed else None)
        entered = asyncio.Event()
        reader = BlockedInput(asyncio.get_running_loop(), entered)
        operation = asyncio.create_task(records.load(reader, "jsonl"))
        try:
            await asyncio.wait_for(entered.wait(), 10)
            operation.cancel()
            with pytest.raises(asyncio.CancelledError):
                await operation
        finally:
            reader.release.set()
        assert await asyncio.to_thread(reader.finished.wait, 10)
        # Taking a fresh writer lock waits for the canceled native write to unwind.
        async with AsyncBeaverDB(path) as reopened, reopened.transaction():
            assert await values(reopened.list("rows")) == [{"number": 0}]


async def test_process_contention_timeout_and_crash(tmp_path):
    path = tmp_path / "list.db"
    env = dict(os.environ, PYTHONUNBUFFERED="1")
    worker = str(Path(__file__).resolve())
    async with AsyncBeaverDB(path) as db:
        records = db.list("shared")
        await records.push("seed")
        crash = await asyncio.create_subprocess_exec(
            sys.executable,
            worker,
            "crash",
            str(path),
            "0",
            env=env,
            stdout=subprocess.PIPE,
            stdin=subprocess.PIPE,
        )
        try:
            assert await asyncio.wait_for(crash.stdout.readline(), 15) == b"locked\n"
            with pytest.raises(TransactionTimeoutError):
                async with db.transaction(timeout=0.03):
                    pass
            pending = asyncio.create_task(records.push("canceled"))
            await asyncio.sleep(0.03)
            assert not pending.done()
            pending.cancel()
            with pytest.raises(asyncio.CancelledError):
                await pending
        finally:
            crash.kill()
            assert await crash.wait() < 0
        async with AsyncBeaverDB(path) as reopened, reopened.transaction():
            assert await values(reopened.list("shared")) == ["seed"]
            assert await reopened.dict("shared").count() == 0
        workers = []
        try:
            for start in (0, 40):
                workers.append(
                    await asyncio.create_subprocess_exec(
                        sys.executable,
                        worker,
                        "append",
                        str(path),
                        str(start),
                        env=env,
                        stdout=subprocess.PIPE,
                        stdin=subprocess.PIPE,
                    )
                )
            for child in workers:
                assert await asyncio.wait_for(child.stdout.readline(), 15) == b"ready\n"
            for child in workers:
                child.stdin.write(b"run\n")
                await child.stdin.drain()
            for child in workers:
                assert await asyncio.wait_for(child.wait(), 25) == 0
        finally:
            for child in workers:
                if child.returncode is None:
                    child.kill()
                    await child.wait()
        result = await values(records)
        assert result[0] == "seed"
        assert sorted(result[1:]) == list(range(80))
        assert [value for value in result[1:] if value < 40] == list(range(40))
        assert [value for value in result[1:] if value >= 40] == list(range(40, 80))
    with sqlite3.connect(path) as sql:
        assert sql.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        assert sql.execute(
            "SELECT count(DISTINCT item_order) FROM __beaver_lists__"
        ).fetchone() == (81,)


async def worker(mode, path, start):
    async with AsyncBeaverDB(path) as db:
        records = db.list("shared")
        if mode == "crash":
            async with db.transaction():
                await records.clear()
                await records.push("uncommitted")
                await db.dict("shared").set("uncommitted", True)
                print("locked", flush=True)
                await asyncio.to_thread(sys.stdin.readline)
        else:
            print("ready", flush=True)
            assert await asyncio.to_thread(sys.stdin.readline) == "run\n"
            for value in range(start, start + 40):
                await records.push(value)


if __name__ == "__main__":
    asyncio.run(worker(sys.argv[1], sys.argv[2], int(sys.argv[3])))
