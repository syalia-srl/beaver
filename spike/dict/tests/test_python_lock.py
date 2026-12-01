"""Locks through the installed wheel."""

import asyncio
import sqlite3
import time

import pytest

from beaver_spike import AsyncBeaverLock, AsyncBeaverDB


def waiter_rows(path, name="shared"):
    connection = sqlite3.connect(path)
    try:
        return connection.execute(
            "SELECT count(*) FROM __beaver_lock_waiters__ WHERE lock_name=?",
            (name,),
        ).fetchone()[0]
    finally:
        connection.close()


async def wait_for(predicate, timeout=5.0):
    deadline = time.monotonic() + timeout
    while not predicate():
        if time.monotonic() > deadline:
            raise AssertionError("condition did not become true")
        await asyncio.sleep(0.01)


def test_factory_shape_and_validation(tmp_path):
    db = AsyncBeaverDB(tmp_path / "shape.db")
    with pytest.raises(ValueError, match="non-empty"):
        db.lock("")
    with pytest.raises(ValueError, match="non-empty"):
        db.lock(1)
    lock = db.lock("shape")
    assert isinstance(lock, AsyncBeaverLock)
    assert "shape" in repr(lock)
    assert "acquired=False" in repr(lock)


@pytest.mark.asyncio
async def test_mutual_exclusion_reentrance_and_owner_safety(tmp_path):
    path = tmp_path / "mutex.db"
    async with AsyncBeaverDB(path) as db:
        first = db.lock("shared")
        second = db.lock("shared")
        assert await first.acquire() is True
        assert first._acquired is True
        assert await first.acquire() is True
        assert await second.acquire(block=False) is False
        assert await second.renew(1.0) is False
        await second.release()
        assert await first.renew(2.0) is True
        assert waiter_rows(path) == 1

        await first.release()
        assert first._acquired is False
        assert await second.acquire(block=False) is True
        assert waiter_rows(path) == 1
        assert await second.clear() is True
        assert second._acquired is False
        assert waiter_rows(path) == 0
        assert await second.clear() is False


@pytest.mark.asyncio
async def test_context_manager_and_failed_enter(tmp_path):
    async with AsyncBeaverDB(tmp_path / "ctx.db") as db:
        async with db.lock("ctx") as held:
            assert held._acquired is True
            assert await db.lock("ctx").acquire(block=False) is False
        assert await db.lock("ctx").acquire(block=False) is True

        holder = db.lock("timeout-ctx")
        assert await holder.acquire() is True
        with pytest.raises(TimeoutError, match="Cannot acquire lock"):
            async with db.lock("timeout-ctx", timeout=0.05):
                pass


@pytest.mark.asyncio
async def test_timeout_and_fair_order(tmp_path):
    async with AsyncBeaverDB(tmp_path / "fair.db") as db:
        holder = db.lock("fair", poll_interval=0.005)
        assert await holder.acquire() is True

        results = []

        async def worker(n):
            lock = db.lock("fair", poll_interval=0.005)
            assert await lock.acquire(timeout=5) is True
            results.append(n)
            await lock.release()

        waiter = db.lock("fair", poll_interval=0.005)
        start = time.monotonic()
        assert await waiter.acquire(timeout=0.15) is False
        assert time.monotonic() - start >= 0.15

        tasks = []
        for n in range(3):
            tasks.append(asyncio.create_task(worker(n)))
            await wait_for(
                lambda n=n: waiter_rows(tmp_path / "fair.db", "fair") == 2 + n
            )
        await holder.release()
        await asyncio.gather(*tasks)
        assert results == [0, 1, 2]


@pytest.mark.asyncio
async def test_expiry_and_renew(tmp_path):
    path = tmp_path / "lease.db"
    async with AsyncBeaverDB(path) as db:
        crashed = db.lock("lease", lock_ttl=0.1)
        assert await crashed.acquire() is True
        await asyncio.sleep(0.2)
        next_lock = db.lock("lease")
        assert await next_lock.acquire(block=False) is True
        # The crashed handle's release cannot delete the new owner's row.
        await crashed.release()
        assert waiter_rows(path, "lease") == 1

        assert await next_lock.renew(1.0) is True
        await asyncio.sleep(0.2)
        assert await db.lock("lease").acquire(block=False) is False
        await next_lock.release()


@pytest.mark.asyncio
async def test_a_cancelled_wait_removes_its_row(tmp_path):
    path = tmp_path / "cancel.db"
    async with AsyncBeaverDB(path) as db:
        holder = db.lock("cancel", poll_interval=0.005)
        assert await holder.acquire() is True
        waiter = db.lock("cancel", poll_interval=0.005)
        pending = asyncio.create_task(waiter.acquire())
        await wait_for(lambda: waiter_rows(path, "cancel") == 2)
        pending.cancel()
        with pytest.raises(asyncio.CancelledError):
            await pending
        await wait_for(lambda: waiter_rows(path, "cancel") == 1)
        assert waiter._acquired is False
        await holder.release()
        assert await waiter.acquire(block=False) is True
        await waiter.release()


@pytest.mark.asyncio
async def test_a_lock_joins_a_transaction_and_cannot_wait_inside_one(tmp_path):
    path = tmp_path / "tx.db"
    async with AsyncBeaverDB(path) as db:
        async with db.transaction():
            lock = db.lock("tx")
            assert await lock.acquire() is True
            assert await lock.renew(1.0) is True
            await lock.release()
        assert waiter_rows(path, "tx") == 0

        with pytest.raises(RuntimeError, match="roll back"):
            async with db.transaction():
                lock = db.lock("tx")
                assert await lock.acquire() is True
                raise RuntimeError("roll back")
        assert waiter_rows(path, "tx") == 0

        holder = db.lock("blocked")
        assert await holder.acquire() is True
        async with db.transaction():
            with pytest.raises(ValueError, match="open transaction"):
                await db.lock("blocked", poll_interval=0.005).acquire()
        await holder.release()


@pytest.mark.asyncio
async def test_manager_lock_names_are_ordinary_names(tmp_path):
    async with AsyncBeaverDB(tmp_path / "managers.db") as db:
        public = db.lock("__lock__dict__prefs")
        internal = db.lock("__internal_lock__dict__prefs", timeout=0.05, lock_ttl=5)
        assert await public.acquire() is True
        assert await internal.acquire() is True
        assert await db.lock("__lock__dict__prefs").acquire(block=False) is False
        await public.release()
        await internal.release()


@pytest.mark.asyncio
async def test_a_closed_database_leaves_the_row_for_the_next_open(tmp_path):
    path = tmp_path / "crash.db"
    async with AsyncBeaverDB(path) as db:
        lock = db.lock("crash", lock_ttl=0.15)
        assert await lock.acquire() is True
    # No release before close: the row is still on disk and expires.
    assert waiter_rows(path, "crash") == 1
    async with AsyncBeaverDB(path) as db:
        await asyncio.sleep(0.3)
        next_lock = db.lock("crash")
        assert await next_lock.acquire(timeout=5) is True
        await next_lock.release()
    assert waiter_rows(path, "crash") == 0
