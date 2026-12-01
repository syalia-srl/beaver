"""Locks through the installed wheel."""

import asyncio
import sqlite3
import time

import pytest

from beaver_spike import AsyncBeaverLock, AsyncBeaverDB, SessionClosedError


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
async def test_a_lock_keeps_its_owner_across_a_committing_transaction(tmp_path):
    path = tmp_path / "boundary.db"
    async with AsyncBeaverDB(path) as db:
        # Acquired outside, released inside the transaction: the release joins
        # the transaction and leaves no row after the commit.
        outside = db.lock("outside")
        assert await outside.acquire() is True
        async with db.transaction():
            await outside.release()
        assert waiter_rows(path, "outside") == 0

        # Acquired inside, renewed and released after the commit: the same
        # waiter id survives the closed session.
        inside = db.lock("inside")
        async with db.transaction():
            assert await inside.acquire() is True
        assert waiter_rows(path, "inside") == 1
        assert await inside.renew(1.0) is True
        await inside.release()
        assert waiter_rows(path, "inside") == 0

        # A separate owner still sees the row while it is held.
        holder = db.lock("owners")
        other = db.lock("owners")
        assert await holder.acquire() is True
        assert await other.acquire(block=False) is False
        await holder.release()
        assert await other.acquire(block=False) is True
        await holder.release()
        assert waiter_rows(path, "owners") == 1
        await other.release()
        assert waiter_rows(path, "owners") == 0


@pytest.mark.asyncio
async def test_transaction_rollback_keeps_the_row_for_the_same_handle(tmp_path):
    path = tmp_path / "rollback.db"
    async with AsyncBeaverDB(path) as db:
        lock = db.lock("release-rollback")
        assert await lock.acquire() is True
        with pytest.raises(RuntimeError, match="roll back"):
            async with db.transaction():
                await lock.release()
                raise RuntimeError("roll back")
        # The delete rolled back, so the row is still ours and the same handle
        # must be able to release it.
        assert waiter_rows(path, "release-rollback") == 1
        await lock.release()
        assert waiter_rows(path, "release-rollback") == 0

        acquired = db.lock("acquire-rollback")
        with pytest.raises(RuntimeError, match="roll back"):
            async with db.transaction():
                assert await acquired.acquire() is True
                raise RuntimeError("roll back")
        assert waiter_rows(path, "acquire-rollback") == 0
        # A blind reentrant return would lie here; the row has to be claimed
        # again under the same waiter id.
        assert await acquired.acquire(block=False) is True
        assert waiter_rows(path, "acquire-rollback") == 1
        await acquired.release()
        assert waiter_rows(path, "acquire-rollback") == 0


@pytest.mark.asyncio
async def test_a_rolled_back_release_leaves_the_row_renewable_by_its_owner(tmp_path):
    path = tmp_path / "renew-rollback.db"
    async with AsyncBeaverDB(path) as db:
        owner = db.lock("renew-rollback", lock_ttl=30)
        assert await owner.acquire() is True
        before = expires_at(path, "renew-rollback")
        with pytest.raises(RuntimeError, match="roll back"):
            async with db.transaction():
                await owner.release()
                raise RuntimeError("roll back")
        # The delete rolled back, so the row is still ours even though the
        # local flag is false. Renewal reads the row instead of the flag.
        assert waiter_rows(path, "renew-rollback") == 1
        assert owner._acquired is False
        assert await owner.renew(60) is True
        assert owner._acquired is True
        extended = expires_at(path, "renew-rollback")
        assert extended > before

        # Another task is a different logical owner: its renewal matches no
        # row and its release removes nothing.
        async def compete():
            assert await owner.renew(60) is False
            await owner.release()

        await asyncio.create_task(compete())
        assert expires_at(path, "renew-rollback") == extended
        assert waiter_rows(path, "renew-rollback") == 1
        await owner.release()
        assert waiter_rows(path, "renew-rollback") == 0


@pytest.mark.asyncio
async def test_a_nested_transaction_keeps_one_owner_and_its_row(tmp_path):
    path = tmp_path / "nested-scope.db"
    async with AsyncBeaverDB(path) as db:
        lock = db.lock("nested-scope")
        async with db.transaction():
            # A nested context in the same task shares the root transaction,
            # not a second writer; the owner joins it and keeps its row.
            async with db.transaction():
                assert await lock.acquire() is True
            assert lock._acquired is True
            assert await lock.renew(60) is True
        assert waiter_rows(path, "nested-scope") == 1
        assert await lock.renew(60) is True
        await lock.release()
        assert waiter_rows(path, "nested-scope") == 0


@pytest.mark.asyncio
async def test_a_closed_handle_does_not_report_a_release_it_did_not_do(tmp_path):
    path = tmp_path / "closed.db"
    db = AsyncBeaverDB(path)
    await db.connect()
    lock = db.lock("closed", lock_ttl=60)
    assert await lock.acquire() is True
    await db.close()
    with pytest.raises(SessionClosedError):
        await lock.release()
    assert lock._acquired is True
    assert waiter_rows(path, "closed") == 1

    async with AsyncBeaverDB(path) as reopened:
        await reopened.lock("closed").clear()
    assert waiter_rows(path, "closed") == 0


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


def expires_at(path, name):
    connection = sqlite3.connect(path)
    try:
        row = connection.execute(
            "SELECT expires_at FROM __beaver_lock_waiters__ WHERE lock_name=?",
            (name,),
        ).fetchone()
        return None if row is None else row[0]
    finally:
        connection.close()


@pytest.mark.asyncio
async def test_two_tasks_sharing_a_handle_are_two_logical_owners(tmp_path):
    path = tmp_path / "shared-handle.db"
    async with AsyncBeaverDB(path) as db:
        shared = db.lock("shared", poll_interval=0.005)
        holding = asyncio.Event()
        release = asyncio.Event()

        async def owner():
            assert await shared.acquire(block=False) is True
            assert shared._acquired is True
            holding.set()
            await release.wait()
            await shared.release()
            assert shared._acquired is False

        task = asyncio.create_task(owner())
        await holding.wait()
        assert waiter_rows(path, "shared") == 1

        # The main task is a different logical owner. Its probe, renewal and
        # release must match nothing, not the task's row.
        assert await shared.acquire(block=False) is False
        assert await shared.renew(5) is False
        await shared.release()
        assert waiter_rows(path, "shared") == 1

        release.set()
        await task
        await asyncio.sleep(0)
        assert task not in shared._owners
        assert waiter_rows(path, "shared") == 0


@pytest.mark.asyncio
async def test_three_tasks_sharing_a_handle_never_hold_together(tmp_path):
    path = tmp_path / "shared-contend.db"
    async with AsyncBeaverDB(path) as db:
        shared = db.lock("shared", poll_interval=0.002)
        inside = 0
        peak = 0
        order = []

        async def contender(n):
            nonlocal inside, peak
            assert await shared.acquire(timeout=10) is True
            inside += 1
            peak = max(peak, inside)
            order.append(n)
            await asyncio.sleep(0.05)
            inside -= 1
            await shared.release()

        assert await shared.acquire() is True
        tasks = [asyncio.create_task(contender(n)) for n in range(3)]
        await wait_for(lambda: waiter_rows(path, "shared") == 4)
        await shared.release()
        await asyncio.gather(*tasks)
        assert peak == 1
        assert sorted(order) == [0, 1, 2]
        assert waiter_rows(path, "shared") == 0


@pytest.mark.asyncio
async def test_a_release_in_another_tasks_transaction_does_not_remove_the_owner(
    tmp_path,
):
    path = tmp_path / "another-context.db"
    async with AsyncBeaverDB(path) as db:
        shared = db.lock("owner", poll_interval=0.005)
        held = asyncio.Event()
        done = asyncio.Event()

        async def owner():
            assert await shared.acquire() is True
            held.set()
            await done.wait()
            await shared.release()

        task = asyncio.create_task(owner())
        await held.wait()
        # Another task joins a transaction and releases the shared object. The
        # delete belongs to that task's own owner, so the owner keeps its row.
        async with db.transaction():
            await shared.release()
        assert waiter_rows(path, "owner") == 1
        assert await shared.renew(5) is False
        done.set()
        await task
        assert waiter_rows(path, "owner") == 0


@pytest.mark.asyncio
async def test_competing_databases_do_not_remove_each_others_rows(tmp_path):
    path = tmp_path / "contexts.db"
    async with AsyncBeaverDB(path) as first, AsyncBeaverDB(path) as second:
        owner = first.lock("cross", poll_interval=0.002)
        assert await owner.acquire(block=False) is True

        probe = second.lock("cross", poll_interval=0.002)
        assert await probe.acquire(block=False) is False
        assert await probe.renew(5) is False
        await probe.release()
        assert waiter_rows(path, "cross") == 1

        # The owner releases inside its own transaction; the delete is not
        # visible to the other database until the commit.
        async with first.transaction():
            await owner.release()
            assert waiter_rows(path, "cross") == 1
        assert waiter_rows(path, "cross") == 0

        assert await probe.acquire(block=False) is True
        await probe.release()
        assert waiter_rows(path, "cross") == 0


@pytest.mark.asyncio
async def test_a_task_keeps_its_owner_across_commit_and_rollback(tmp_path):
    path = tmp_path / "task-scope.db"
    async with AsyncBeaverDB(path) as db:
        lock = db.lock("task-scope", poll_interval=0.002)
        seen = {}

        async def run():
            async with db.transaction():
                assert await lock.acquire(block=False) is True
            seen["renewed"] = await lock.renew(5) is True
            await lock.release()
            try:
                async with db.transaction():
                    assert await lock.acquire(block=False) is True
                    raise RuntimeError("roll back")
            except RuntimeError:
                pass
            seen["rows_after_rollback"] = waiter_rows(path, "task-scope")
            seen["reacquired"] = await lock.acquire(block=False) is True
            await lock.release()

        task = asyncio.create_task(run())
        await task
        assert seen == {
            "renewed": True,
            "rows_after_rollback": 0,
            "reacquired": True,
        }
        await asyncio.sleep(0)
        assert task not in lock._owners
        assert waiter_rows(path, "task-scope") == 0


@pytest.mark.asyncio
async def test_concurrent_nonblocking_probes_leave_the_owner_alone(tmp_path):
    path = tmp_path / "probe.db"
    async with AsyncBeaverDB(path) as db:
        shared = db.lock("probe", poll_interval=0.002)
        assert await shared.acquire() is True

        async def probe():
            return await shared.acquire(block=False)

        results = await asyncio.gather(probe(), probe())
        assert results == [False, False]
        assert waiter_rows(path, "probe") == 1

        await shared.release()
        assert waiter_rows(path, "probe") == 0
        assert await shared.acquire(block=False) is True
        await shared.release()


@pytest.mark.asyncio
async def test_a_cancelled_task_removes_its_row_and_binding(tmp_path):
    path = tmp_path / "cancel-task.db"
    async with AsyncBeaverDB(path) as db:
        shared = db.lock("cancel", poll_interval=0.005)
        assert await shared.acquire() is True
        task = asyncio.create_task(shared.acquire(timeout=10))
        await wait_for(lambda: waiter_rows(path, "cancel") == 2)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        await wait_for(lambda: waiter_rows(path, "cancel") == 1)
        await asyncio.sleep(0)
        assert task not in shared._owners
        # The holder's row and claim survived the cancelled probe.
        assert shared._acquired is True
        await shared.release()
        assert waiter_rows(path, "cancel") == 0


@pytest.mark.asyncio
async def test_only_the_owner_can_renew_the_lease(tmp_path):
    path = tmp_path / "renew-owner.db"
    async with AsyncBeaverDB(path) as db:
        owner = db.lock("renew", lock_ttl=0.4, poll_interval=0.005)
        held = asyncio.Event()
        ask_renew = asyncio.Event()
        done = asyncio.Event()

        async def hold():
            assert await owner.acquire() is True
            held.set()
            await ask_renew.wait()
            renewed = await owner.renew(5)
            await done.wait()
            await owner.release()
            return renewed

        task = asyncio.create_task(hold())
        await held.wait()
        before = expires_at(path, "renew")
        assert await owner.renew(5) is False
        assert expires_at(path, "renew") == before
        ask_renew.set()
        await wait_for(lambda: expires_at(path, "renew") > before)
        done.set()
        assert await task is True
        assert waiter_rows(path, "renew") == 0


@pytest.mark.asyncio
async def test_a_task_that_exits_holding_leaves_only_a_lease(tmp_path):
    path = tmp_path / "task-exit.db"
    async with AsyncBeaverDB(path) as db:
        shared = db.lock("exit", poll_interval=0.005)

        async def hold():
            assert await shared.acquire(block=False) is True

        task = asyncio.create_task(hold())
        await task
        await asyncio.sleep(0)
        assert task not in shared._owners
        # The lease outlives the task, as a crashed holder's does; the next
        # owner cannot take it until it expires or an admin clears it.
        assert waiter_rows(path, "exit") == 1
        assert await shared.acquire(block=False) is False
        assert await shared.clear() is True
        assert waiter_rows(path, "exit") == 0


@pytest.mark.asyncio
async def test_a_lock_operation_outside_a_task_is_refused(tmp_path):
    db = AsyncBeaverDB(tmp_path / "outside.db")
    lock = db.lock("outside")
    seen = []

    def callback():
        try:
            lock._handle()
        except RuntimeError as error:
            seen.append(str(error))

    asyncio.get_running_loop().call_soon(callback)
    await asyncio.sleep(0)
    assert seen == ["a lock operation must run inside an asyncio task"]
