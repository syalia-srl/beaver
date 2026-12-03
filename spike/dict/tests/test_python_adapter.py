"""Error translations and Python facade lifecycle races in the installed wheel."""

import asyncio
import io
import sqlite3
import subprocess
import sys
from contextlib import closing

import pytest
from pydantic import BaseModel

from beaver_spike import (
    AsyncBeaverDB,
    BeaverIncompatibleSchemaError,
    SessionClosedError,
    _native,
)


class Item(BaseModel):
    value: int


@pytest.mark.asyncio
async def test_native_error_translations_and_stream_eof(tmp_path):
    legacy = tmp_path / "legacy.db"
    with closing(sqlite3.connect(legacy)) as sql:
        sql.execute("PRAGMA user_version = 1000")
    with pytest.raises(BeaverIncompatibleSchemaError):
        await AsyncBeaverDB(legacy).connect()
    with pytest.raises(RuntimeError):
        await AsyncBeaverDB(tmp_path / "missing-directory" / "db").connect()
    with pytest.raises(ValueError, match="timeout"):
        await AsyncBeaverDB(":memory:", connection_timeout=-1).connect()
    async with AsyncBeaverDB(":memory:") as db:
        native = db._connected().dict("native")
        with pytest.raises(ValueError, match="format"):
            native.export_file("unknown", tmp_path / "out")
        with pytest.raises(ValueError, match="strategy"):
            native.import_stream("json", "unknown", io.StringIO(""))
        with pytest.raises(ValueError):
            native.set("k", "{", None)
        with pytest.raises(ValueError):
            _native.validate_list_json("{")
        with pytest.raises(OSError):
            await native.export_file("json", tmp_path / "missing-directory" / "dump")
        tx = await db._connected().transaction(True)
        await tx.finish(False)
        with pytest.raises(SessionClosedError):
            await tx.dict("native").count()


@pytest.mark.asyncio
async def test_dict_validation_and_export(tmp_path):
    async with AsyncBeaverDB(":memory:") as db:
        with pytest.raises(TypeError, match="name"):
            db.dict(123)
        with pytest.raises(TypeError, match="secret"):
            db.dict("d", secret=123)
        d = db.dict("d", Item)
        with pytest.raises(TypeError, match="key"):
            await d.get(123)
        with pytest.raises(ValueError, match="strategy"):
            await d.load(io.StringIO(""), strategy="merge")
        with pytest.raises(ValueError, match="finite and positive"):
            d.batched().set("k", {"value": 1}, float("inf"))
        async with d.batched():
            pass
        async with d.batched() as batch:
            batch.set("k", {"value": 1}, 100)
        assert await d.fetch("k") == Item(value=1)
        assert await d.dump() == {
            "metadata": {"type": "Dict", "name": "d", "count": 1, "encrypted": False},
            "items": [{"key": "k", "value": {"value": 1}}],
        }
        fp = io.StringIO()
        await d.dump(fp, "jsonl")
        assert fp.getvalue() == '{"key": "k", "value": {"value": 1}}\n'
        for malformed in (
            "[]",
            '{"items":{}}',
            '{"items":[],"items":[]}',
            '{"items":[[]]}',
            '{"items":[{"key":null,"value":1}]}',
            '{"items":[{"key":"k"}]}',
        ):
            with pytest.raises(ValueError):
                await d.load(io.StringIO(malformed))
            assert await d.get("k") == Item(value=1)


@pytest.mark.asyncio
async def test_lifecycle_and_encrypted_scope_cache():
    db = AsyncBeaverDB(":memory:")
    d = db.dict("d", secret="test credential")
    with pytest.raises(SessionClosedError, match="not connected"):
        await d.count()
    async with db:
        assert await db.connect() is db
        tx = db.transaction()
        async with tx:
            with pytest.raises(RuntimeError, match="already active"):
                await tx.__aenter__()
            with pytest.raises(RuntimeError, match="active transactions"):
                await db.close()
            await d.set("k", 1)
            async with db.transaction():
                assert await d.get("k") == 1
        assert await d.get("k") == 1
        async with db.transaction():
            assert await d.get("k") == 1
        await d.set("m", 2)
        rows = d.items()
        assert await anext(rows) == ("k", 1)
        await db.close()
        with pytest.raises(SessionClosedError, match="closed during iteration"):
            await anext(rows)


@pytest.mark.asyncio
async def test_close_during_native_acquisition(monkeypatch):
    db = AsyncBeaverDB(":memory:")
    await db.connect()
    native = db._connected()

    class Delayed:
        async def transaction(self, *args):
            tx = await native.transaction(*args)
            await db.close()
            return tx

        async def encrypted_dict(self, *args):
            handle = await native.encrypted_dict(*args)
            await db.close()
            return handle

    monkeypatch.setattr(db, "_db", Delayed())
    with pytest.raises(SessionClosedError, match="during transaction acquisition"):
        async with db.transaction():
            pytest.fail("transaction entered after close")
    monkeypatch.setattr(db, "_db", Delayed())
    with pytest.raises(SessionClosedError, match="during authentication"):
        await db.dict("secret", secret="test credential").count()


@pytest.mark.parametrize("initialized", [False, True])
def test_native_shutdown_rejects_future_operations(initialized):
    script = """
import atexit
import asyncio
import sys

callbacks = []
register = atexit.register
def record(function, *args, **kwargs):
    callbacks.append(function)
    return register(function, *args, **kwargs)

atexit.register = record
from beaver_spike import AsyncBeaverDB
atexit.register = register
shutdown = next(function for function in callbacks if function.__name__ == "shutdown")

async def main():
    if sys.argv[1] == "True":
        await AsyncBeaverDB(":memory:").connect()
    shutdown()
    try:
        await AsyncBeaverDB(":memory:").connect()
    except RuntimeError as exc:
        assert "runtime has shut down" in str(exc)
    else:
        raise AssertionError("open succeeded after runtime shutdown")

asyncio.run(main())
"""
    subprocess.run(
        [sys.executable, "-I", "-c", script, str(initialized)], check=True, timeout=15
    )


@pytest.mark.asyncio
@pytest.mark.parametrize("already_finished", [False, True])
async def test_cancellation_during_commit_rechecks_rollback(
    monkeypatch, already_finished
):
    db = AsyncBeaverDB(":memory:")
    async with db:
        native_db = db._connected()
        commit_started = asyncio.Event()
        rollback_started = asyncio.Event()
        release_rollback = asyncio.Event()

        class DelayedTransaction:
            def __init__(self, tx):
                self.tx = tx

            def dict(self, name):
                return self.tx.dict(name)

            def lock(self, *args):
                return self.tx.lock(*args)

            def finish(self, commit):
                if commit:
                    commit_started.set()
                    return asyncio.get_running_loop().create_future()

                async def finish_rollback():
                    rollback_started.set()
                    await release_rollback.wait()
                    await self.tx.finish(False)
                    if already_finished:
                        raise SessionClosedError("already finished")

                return asyncio.create_task(finish_rollback())

        class DelayedDatabase:
            async def transaction(self, *args):
                return DelayedTransaction(await native_db.transaction(*args))

        monkeypatch.setattr(db, "_db", DelayedDatabase())

        async def write():
            async with db.transaction():
                await db.dict("d").set("temporary", True)

        writer = asyncio.create_task(write())
        await commit_started.wait()
        writer.cancel()
        await rollback_started.wait()
        if not already_finished:
            writer.cancel()
            await asyncio.sleep(0)
        release_rollback.set()
        with pytest.raises(asyncio.CancelledError):
            await writer
        assert not await native_db.dict("d").contains("temporary")


@pytest.mark.asyncio
async def test_close_waits_for_orphan_rollback(monkeypatch):
    db = AsyncBeaverDB(":memory:")
    async with db:
        native_db = db._connected()
        rollback_started = asyncio.Event()
        release = asyncio.Event()

        class DelayedTransaction:
            def __init__(self, tx):
                self.tx = tx

            def finish(self, commit):
                assert not commit

                async def rollback():
                    rollback_started.set()
                    await release.wait()
                    await self.tx.finish(False)

                return asyncio.create_task(rollback())

        class DelayedDatabase:
            async def transaction(self, *args):
                return DelayedTransaction(await native_db.transaction(*args))

        monkeypatch.setattr(db, "_db", DelayedDatabase())

        async def orphan():
            await db.transaction().__aenter__()

        owner = asyncio.create_task(orphan())
        await owner
        await rollback_started.wait()
        # A cleanup callback repeated after its scope was removed is harmless.
        db._release_orphan(owner)
        closing_task = asyncio.create_task(db.close())
        await asyncio.sleep(0)
        assert not closing_task.done()
        release.set()
        await closing_task
        assert not db._orphan_rollbacks
