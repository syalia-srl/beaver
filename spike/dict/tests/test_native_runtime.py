"""Run against the installed wheel, with no source package on PYTHONPATH."""

import sqlite3
import subprocess
import sys
from contextlib import closing

import pytest

from beaver_spike import AsyncBeaverDB, TransactionTimeoutError


class RollBack(Exception):
    pass


@pytest.mark.asyncio
@pytest.mark.parametrize("holder", ["sqlite3", "wheel"])
async def test_same_process_writer_timeout_and_rollback(tmp_path, holder):
    path = tmp_path / "shared.db"
    async with AsyncBeaverDB(path) as db:
        d = db.dict("shared")
        with closing(sqlite3.connect(path, timeout=0.025)) as sql:
            sql.execute("CREATE TABLE witness (value TEXT)")
            sql.commit()
            if holder == "sqlite3":
                sql.execute("BEGIN IMMEDIATE")
                sql.execute("INSERT INTO witness VALUES ('discard')")
                try:
                    with pytest.raises(TransactionTimeoutError):
                        async with db.transaction(timeout=0.025):
                            pytest.fail("wheel acquired the sqlite3 writer's lock")
                    assert sql.in_transaction
                finally:
                    sql.rollback()
            else:
                with pytest.raises(RollBack):
                    async with db.transaction():
                        await d.set("discard", True)
                        with pytest.raises(sqlite3.OperationalError) as blocked:
                            sql.execute("BEGIN IMMEDIATE")
                        assert blocked.value.sqlite_errorcode == sqlite3.SQLITE_BUSY
                        assert not sql.in_transaction
                        raise RollBack

            assert not await d.contains("discard")
            assert sql.execute("SELECT value FROM witness").fetchall() == []
            with sql:
                sql.execute("INSERT INTO witness VALUES ('committed')")
            async with db.transaction(timeout=0.2):
                await d.set("committed", True)
            assert await d.get("committed") is True
            assert sql.execute("PRAGMA integrity_check").fetchone() == ("ok",)


def test_interpreter_joins_canceled_import_callback(tmp_path):
    # Register the verifier first so it runs after Beaver's atexit handler.
    # The canceled import must leave its Python read running until atexit.
    script = r"""
import atexit
import asyncio
from pathlib import Path
import sys
import threading
import time

marker = Path(sys.argv[1])
started = threading.Event()
release = threading.Event()
finished = threading.Event()


@atexit.register
def verify_joined():
    if finished.is_set():
        marker.write_text("joined")


from beaver_spike import AsyncBeaverDB

atexit.register(release.set)


class Reader:
    def read(self, size):
        started.set()
        if not release.wait(5):
            raise RuntimeError("atexit did not release reader")
        time.sleep(0.1)
        finished.set()
        return ""


async def main():
    async with AsyncBeaverDB(":memory:") as db:
        operation = asyncio.create_task(db.dict("items").load(Reader(), "jsonl"))
        async with asyncio.timeout(5):
            while not started.is_set():
                await asyncio.sleep(0.001)
        operation.cancel()
        try:
            await operation
        except asyncio.CancelledError:
            pass
        else:
            raise AssertionError("import was not canceled")
        assert not finished.is_set()


asyncio.run(main())
"""
    marker = tmp_path / "shutdown"
    process = subprocess.run(
        [sys.executable, "-I", "-X", "faulthandler", "-c", script, str(marker)],
        capture_output=True,
        text=True,
        timeout=15,
        cwd=tmp_path,
    )
    assert process.returncode == 0, process.stderr
    assert marker.exists(), "the interpreter exited while the reader was running"
    assert marker.read_text() == "joined"


@pytest.mark.asyncio
async def test_snapshot_conflict_requires_a_fresh_transaction(tmp_path):
    from beaver_spike import SnapshotConflictError

    path = tmp_path / "snapshot.db"
    async with AsyncBeaverDB(path) as reader, AsyncBeaverDB(path) as writer:
        await writer.dict("state").set("count", 0)
        with pytest.raises(SnapshotConflictError):
            async with reader.transaction(write=False):
                assert await reader.dict("state").get("count") == 0
                await writer.dict("state").set("count", 1)
                assert await reader.dict("state").get("count") == 0
                await reader.dict("state").set("count", 2)
        assert await reader.dict("state").get("count") == 1


@pytest.mark.asyncio
async def test_cancel_default_wait_with_independent_writer(tmp_path):
    import asyncio

    path = tmp_path / "blocked.db"
    async with AsyncBeaverDB(path) as holder, AsyncBeaverDB(path) as waiter:
        async with holder.transaction():
            pending = asyncio.create_task(waiter.dict("state").set("cancelled", True))
            await asyncio.sleep(0.05)
            assert not pending.done()
            pending.cancel()
            with pytest.raises(asyncio.CancelledError):
                await asyncio.wait_for(pending, 2)
        await waiter.dict("state").set("after", True)
        assert not await waiter.dict("state").contains("cancelled")
