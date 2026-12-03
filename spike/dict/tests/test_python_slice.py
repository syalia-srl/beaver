"""Run against the wheel installed in the test interpreter."""

import asyncio
import io
import json
import secrets
import sys
import threading

import pytest
from pydantic import BaseModel, ValidationError

from beaver_spike import (
    AsyncBeaverDB,
    CredentialError,
    SessionClosedError,
    TransactionTimeoutError,
)


class Item(BaseModel):
    label: str
    rank: int


@pytest.mark.asyncio
async def test_typed_credentials_and_python_defaults(tmp_path):
    secret = secrets.token_urlsafe()
    async with AsyncBeaverDB(tmp_path / "beaver.db") as db:
        vault = db.dict("vault", Item, secret)
        marker = object()
        assert await vault.fetch("absent", marker) is marker
        assert await vault.pop("absent", marker) is marker
        with pytest.raises(KeyError):
            await vault.get("absent")
        with pytest.raises(CredentialError):
            await db.dict("vault").count()
        with pytest.raises(CredentialError):
            await db.dict("vault").get("absent")
        wrong_secret = secrets.token_urlsafe()
        wrong_handle = db.dict("vault", Item, wrong_secret)
        with pytest.raises(CredentialError) as info:
            await wrong_handle.get("absent")
        assert all(
            wrong_secret not in text for text in (repr(wrong_handle), str(info.value))
        )
        with pytest.raises(ValidationError):
            await vault.set("bad", {"label": "missing rank"})
        await vault.set("", Item(label="café", rank=1 << 120))
        assert [key async for key in vault] == [""]
        assert (await vault.pop("")).rank == 1 << 120
        untyped = db.dict("nulls")
        await untyped.set("null", None)
        assert await untyped.pop("null", marker) is None
        assert await untyped.pop("null", marker) is marker


@pytest.mark.asyncio
async def test_paged_iteration_scope_and_cancellation():
    async with AsyncBeaverDB(":memory:", connection_timeout=0.1) as db:
        d = db.dict("paged")
        async with d.batched() as batch:
            for index in range(140):
                batch[f"{index:03}"] = index
        assert [value async for value in d.values()] == list(range(140))
        async with db.transaction():
            pages = d.items()
            assert await anext(pages) == ("000", 0)
            with pytest.raises(SessionClosedError):
                await asyncio.create_task(anext(pages))
            assert await d.count() == 140

        started = asyncio.Event()

        async def iterate():
            async for key in d.keys():
                assert key == "000"
                started.set()
                await asyncio.Future()

        waiter = asyncio.create_task(iterate())
        await started.wait()
        waiter.cancel()
        with pytest.raises(asyncio.CancelledError):
            await waiter
        async with db.transaction(timeout=0.1):
            await d.set("after", True)


@pytest.mark.asyncio
async def test_transaction_acquisition_body_and_orphan_cancellation():
    async with AsyncBeaverDB(":memory:", connection_timeout=0.2) as db:
        d = db.dict("scopes")
        ready = asyncio.Event()

        async def hold():
            async with db.transaction():
                await d.set("temporary", True)
                ready.set()
                await asyncio.Future()

        holder = asyncio.create_task(hold())
        await ready.wait()
        with pytest.raises(TransactionTimeoutError):
            async with db.transaction(timeout=0.01):
                pytest.fail("a different task entered the transaction")
        acquiring = asyncio.create_task(hold())
        await asyncio.sleep(0)
        acquiring.cancel()
        with pytest.raises(asyncio.CancelledError):
            await acquiring
        holder.cancel()
        with pytest.raises(asyncio.CancelledError):
            await holder
        assert not await d.contains("temporary")

        async def leak():
            context = db.transaction()
            await context.__aenter__()
            await d.set("orphan", True)
            return context

        leaked_context = await asyncio.create_task(leak())
        async with db.transaction():
            with pytest.raises(RuntimeError):
                async with db.transaction():
                    await d.set("nested", True)
                    raise RuntimeError("caught by the owner")
            with pytest.raises(SessionClosedError):
                await leaked_context.__aexit__(None, None, None)
        assert await d.get("nested") is True
        assert not await d.contains("orphan")


@pytest.mark.parametrize("format", ["json", "jsonl"])
@pytest.mark.parametrize("strategy", ["append", "overwrite"])
@pytest.mark.asyncio
async def test_filelike_interchange_and_late_invalid_input(format, strategy):
    async with AsyncBeaverDB(":memory:") as db:
        source = db.dict("source", Item)
        dest = db.dict("destination", Item)
        await source.set("café", Item(label="é" * 9000, rank=1))
        await dest.set("previous", Item(label="keep on failure", rank=2))
        out = io.StringIO()
        assert await source.dump(out, format, 4) is None
        exported = out.getvalue()
        if format == "json":
            assert '\n    "metadata":' in exported
            assert json.loads(exported)["metadata"] == {
                "type": "Dict",
                "name": "source",
                "count": 1,
                "encrypted": False,
            }
        malformed = exported + "{"
        with pytest.raises(ValueError):
            await dest.load(io.StringIO(malformed), format, strategy)
        assert await dest.contains("previous")
        assert not await dest.contains("café")
        await dest.load(io.StringIO(exported), format, strategy)
        assert await dest.contains("previous") is (strategy == "append")
        assert (await dest.get("café")).label == "é" * 9000


@pytest.mark.asyncio
async def test_canceled_import_rolls_back_after_blocked_read():
    started = threading.Event()
    release = threading.Event()

    class Input:
        def __init__(self):
            self.first = True

        def read(self, size):
            if self.first:
                self.first = False
                return '{"key":"partial","value":1}\n'
            started.set()
            if not release.wait(3):
                raise RuntimeError("test did not release import reader")
            return ""

    async with AsyncBeaverDB(":memory:", connection_timeout=2) as db:
        d = db.dict("interrupted_import")
        await d.set("original", True)
        task = asyncio.create_task(d.load(Input(), "jsonl"))
        try:
            assert await asyncio.to_thread(started.wait, 2)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
        finally:
            release.set()
        assert await d.get("original") is True
        assert not await d.contains("partial")


@pytest.mark.asyncio
async def test_rolled_back_credentials_are_not_cached():
    async with AsyncBeaverDB(":memory:") as db:
        d = db.dict("vault", secret=secrets.token_urlsafe())
        with pytest.raises(RuntimeError):
            async with db.transaction():
                await d.set("transient", True)
                raise RuntimeError("rollback")
        assert await db.dict("vault").count() == 0
        assert await d.count() == 0
        with pytest.raises(CredentialError):
            await db.dict("vault").count()


@pytest.mark.asyncio
async def test_cross_connection_deadline_and_canceled_acquisition(tmp_path):
    path = tmp_path / "shared.db"
    async with AsyncBeaverDB(path) as holder, AsyncBeaverDB(path) as contender:
        async with holder.transaction():
            with pytest.raises(TransactionTimeoutError):
                async with contender.transaction(timeout=0.01):
                    pytest.fail("entered despite another connection's write lock")

            async def acquire():
                async with contender.transaction():
                    pytest.fail("entered despite another connection's write lock")

            task = asyncio.create_task(acquire())
            await asyncio.sleep(0.02)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task

        async with contender.transaction(timeout=0.2):
            await contender.dict("shared").set("written", True)
        assert await holder.dict("shared").get("written") is True


@pytest.mark.parametrize(
    ("format", "malformed"),
    [
        ("json", '{"items":[{"key":"new","value":1},{}]}'),
        ("jsonl", '{"key":"new","value":1}\n{'),
    ],
)
@pytest.mark.asyncio
async def test_untyped_import_failure_leaves_outer_transaction_usable(
    format, malformed
):
    async with AsyncBeaverDB(":memory:") as db:
        d = db.dict("import")
        async with db.transaction():
            await d.set("prior", True)
            with pytest.raises(ValueError):
                await d.load(io.StringIO(malformed), format)
            assert await d.contains("prior")
            assert not await d.contains("new")
            await d.set("after", True)
        assert await d.count() == 2


@pytest.mark.asyncio
async def test_asyncio_deadline_with_external_sqlite_writer(tmp_path):
    path = tmp_path / "external.db"
    async with AsyncBeaverDB(path) as db:
        blocker_script = """
import sqlite3
import sys
with sqlite3.connect(sys.argv[1]) as connection:
    connection.execute("BEGIN IMMEDIATE")
    print("locked", flush=True)
    sys.stdin.read()
"""
        blocker = await asyncio.create_subprocess_exec(
            sys.executable,
            "-c",
            blocker_script,
            str(path),
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
        )
        try:
            assert await asyncio.wait_for(blocker.stdout.readline(), 3) == b"locked\n"
            with pytest.raises(TimeoutError):
                async with asyncio.timeout(0.05):
                    async with db.transaction():
                        pytest.fail("entered despite an external write lock")
        finally:
            blocker.stdin.close()
            assert await asyncio.wait_for(blocker.wait(), 3) == 0
        async with db.transaction(timeout=0.2):
            await db.dict("shared").set("written", True)
