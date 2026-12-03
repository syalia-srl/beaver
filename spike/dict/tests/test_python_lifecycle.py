"""The 2.5 manager lifecycle and factory cache through the installed wheel.

Every data manager in 2.5 inherits ``locked``, ``acquire``, ``release``,
``renew``, ``cache`` and the async context manager from ``AsyncBeaverBase``.
The wheel delegates the lock to the shared Rust core under the released public
and internal names. This suite exercises all eleven families, contention,
per-task ownership, transaction scoping, cancellation, the argument-sensitive
factory cache, the no-op cache and ``dict.is_system``.
"""

import asyncio
import sqlite3
import time

import pytest

from beaver_spike import AsyncBeaverDB

KINDS = {
    "dict": "dict",
    "list": "list",
    "queue": "queue",
    "log": "log",
    "blob": "blob",
    "docs": "documents",
    "vectors": "vectors",
    "sketch": "sketch",
    "graph": "graph",
    "channel": "channel",
    "events": "events",
}

FACTORIES = {
    "dict": lambda db, name: db.dict(name),
    "list": lambda db, name: db.list(name),
    "queue": lambda db, name: db.queue(name),
    "log": lambda db, name: db.log(name),
    "blob": lambda db, name: db.blob(name),
    "docs": lambda db, name: db.docs(name),
    "vectors": lambda db, name: db.vectors(name),
    "sketch": lambda db, name: db.sketch(name),
    "graph": lambda db, name: db.graph(name),
    "channel": lambda db, name: db.channel(name),
    "events": lambda db, name: db.events(name),
}


def waiter_rows(path, name):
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


@pytest.mark.parametrize("family", sorted(FACTORIES))
@pytest.mark.asyncio
async def test_every_manager_carries_the_released_lifecycle(tmp_path, family):
    path = tmp_path / f"{family}.db"
    async with AsyncBeaverDB(path) as db:
        manager = FACTORIES[family](db, "x")
        kind = KINDS[family]

        for method in (
            "acquire",
            "release",
            "renew",
            "__aenter__",
            "__aexit__",
        ):
            assert callable(getattr(manager, method)), method
        assert manager.locked is False
        assert type(manager.cache).__name__ == "DummyCache"
        assert manager.cache.stats().operations == 0
        assert manager._lock._lock_name == f"__lock__{kind}__x"
        assert manager._internal_lock._lock_name == f"__internal_lock__{kind}__x"
        assert manager._lock._timeout is None
        assert manager._lock._lock_ttl == 60.0
        assert manager._lock._poll_interval == 0.1
        assert manager._internal_lock._timeout == 5.0
        assert manager._internal_lock._lock_ttl == 5.0
        assert manager._internal_lock._poll_interval == 0.005

        assert await manager.acquire() is True
        assert manager.locked is True
        assert waiter_rows(path, f"__lock__{kind}__x") == 1
        # Re-entering as the same task's owner is a success, as in 2.5.
        assert await manager.acquire() is True
        assert await manager.renew(1.0) is True
        await manager.release()
        assert manager.locked is False
        assert waiter_rows(path, f"__lock__{kind}__x") == 0

        async with FACTORIES[family](db, "x") as held:
            assert held is manager
            assert held.locked is True
        assert manager.locked is False


@pytest.mark.asyncio
async def test_two_tasks_contend_and_own_one_row_each(tmp_path):
    path = tmp_path / "contend.db"
    async with AsyncBeaverDB(path) as db:
        manager = db.dict("shared")
        name = "__lock__dict__shared"
        order = []

        async def worker(tag):
            assert await manager.acquire(block=False) is True
            order.append(tag)
            assert manager.locked is True
            await asyncio.sleep(0.05)
            await manager.release()

        first = asyncio.create_task(worker("first"))
        await wait_for(lambda: waiter_rows(path, name) == 1)
        assert manager.locked is False  # the main task owns nothing
        assert await manager.acquire(block=False) is False
        assert await manager.renew() is False
        await manager.release()
        assert waiter_rows(path, name) == 1  # the other task's row stays
        await first
        second = asyncio.create_task(worker("second"))
        await second
        assert order == ["first", "second"]
        assert waiter_rows(path, name) == 0


@pytest.mark.asyncio
async def test_a_manager_lock_joins_a_transaction(tmp_path):
    path = tmp_path / "tx.db"
    async with AsyncBeaverDB(path) as db:
        name = "__lock__dict__tx"
        async with db.transaction():
            manager = db.dict("tx")
            assert await manager.acquire() is True
            assert await manager.renew(1.0) is True
        assert waiter_rows(path, name) == 1
        await manager.release()
        assert waiter_rows(path, name) == 0

        async with db.transaction():
            assert await manager.acquire() is True
            await manager.release()
        assert waiter_rows(path, name) == 0

        with pytest.raises(RuntimeError):
            async with db.transaction():
                assert await manager.acquire() is True
                raise RuntimeError("rollback")
        assert waiter_rows(path, name) == 0
        assert await manager.renew() is False
        await manager.release()
        assert await manager.acquire(block=False) is True
        await manager.release()


@pytest.mark.asyncio
async def test_a_blocking_wait_inside_an_open_transaction_is_refused(tmp_path):
    async with AsyncBeaverDB(tmp_path / "hold.db") as db:
        holder = db.dict("held")
        assert await holder.acquire() is True
        # A second owner, created outside the transaction, cannot wait inside
        # it: the transaction holds the writer and the holder could never
        # release. A re-entrant call from the same task is not a wait.
        waiter = db.lock("__lock__dict__held", timeout=1.0, poll_interval=0.005)
        with pytest.raises(ValueError, match="transaction"):
            async with db.transaction():
                await waiter.acquire()
        await holder.release()


@pytest.mark.asyncio
async def test_a_cancelled_manager_wait_removes_its_row(tmp_path):
    path = tmp_path / "cancel.db"
    async with AsyncBeaverDB(path) as db:
        manager = db.dict("cancel")
        name = "__lock__dict__cancel"

        async def hold():
            assert await manager.acquire(lock_ttl=0.2) is True
            await asyncio.sleep(30)

        holder = asyncio.create_task(hold())
        await wait_for(lambda: waiter_rows(path, name) == 1)

        pending = asyncio.create_task(manager.acquire())
        await wait_for(lambda: waiter_rows(path, name) == 2)
        pending.cancel()
        with pytest.raises(asyncio.CancelledError):
            await pending
        await wait_for(lambda: waiter_rows(path, name) == 1)
        assert manager.locked is False  # the main task owns nothing

        # A cancelled holder leaves its lease, as a crashed process does. The
        # next poll reaps it once the short TTL has passed.
        holder.cancel()
        with pytest.raises(asyncio.CancelledError):
            await holder
        assert waiter_rows(path, name) == 1
        await asyncio.sleep(0.25)
        assert await manager.acquire(block=False) is True
        assert waiter_rows(path, name) == 1
        await manager.release()
        assert waiter_rows(path, name) == 0


@pytest.mark.asyncio
async def test_the_factory_cache_is_argument_sensitive(tmp_path):
    async with AsyncBeaverDB(tmp_path / "factory.db") as db:
        # Same shape, same object.
        assert db.dict("x") is db.dict("x")
        assert db.list("x") is db.list("x")
        assert db.queue("x") is db.queue("x")
        assert db.blob("x") is db.blob("x")
        assert db.docs("x") is db.docs("x")
        assert db.graph("x") is db.graph("x")
        assert db.graphs("x") is db.graph("x")
        assert db.channel("x") is db.channel("x")
        assert db.events("x") is db.events("x")
        assert db.log("x", indexed=["a"]) is db.log("x", indexed=["a"])
        assert db.log("x", indexed=["a"]) is not db.log("x", indexed=["b"])
        assert db.sketch("x", capacity=10) is not db.sketch("x", capacity=20)
        assert db.vectors("x", dim=3) is not db.vectors("x", dim=4)
        # A different shape gets its own manager, as on 2.5 main after #43.
        assert db.dict("x", secret="a") is not db.dict("x")
        assert db.dict("x", secret="a") is db.dict("x", secret="a")

        # The cache does not outlive the database generation.
        old = db.dict("generation")
        await db.close()
        await db.connect()
        assert db.dict("generation") is not old


@pytest.mark.asyncio
async def test_singleton_is_reachable_directly(tmp_path):
    from beaver_spike import AsyncBeaverDict

    async with AsyncBeaverDB(tmp_path / "singleton.db") as db:
        one = db.singleton(AsyncBeaverDict, "x", model=None, secret=None)
        assert one is db.dict("x")
        assert db.singleton(AsyncBeaverDict, "x", model=None, secret="s") is not one


@pytest.mark.asyncio
async def test_cache_is_the_released_no_op(tmp_path):
    async with AsyncBeaverDB(tmp_path / "cache.db") as db:
        cache = db.cache()
        assert type(cache).__name__ == "DummyCache"
        assert cache.get("k") is None
        cache.set("k", 1)
        assert cache.get("k") is None
        cache.pop("k")
        cache.invalidate()
        cache.touch()
        stats = cache.stats()
        assert (stats.hits, stats.misses, stats.invalidations) == (0, 0, 0)
        assert (stats.sets, stats.pops, stats.reads, stats.operations) == (0, 0, 0, 0)
        assert stats.hit_rate == 0.0
        assert db.dict("x").cache.get("anything") is None


def test_is_system_matches_25_and_stays_protected(tmp_path):
    from beaver_spike import _native

    db = AsyncBeaverDB(tmp_path / "system.db")
    try:
        for name in ("__metadata__", "__security__", "__beaver_event_registry__"):
            assert db.dict(name).is_system() is True
            assert _native.is_system_name(name) is True
        assert db.dict("plain").is_system() is False
        assert _native.is_system_name("") is False
        assert _native.is_system_name("__metadat__") is False
    finally:
        # No connect: ``is_system`` is a pure predicate, as in 2.5.
        pass


@pytest.mark.asyncio
async def test_reserved_names_never_bypass_the_engine_guards(tmp_path):
    async with AsyncBeaverDB(tmp_path / "reserved.db") as db:
        for name in ("__metadata__", "__security__", "__beaver_event_registry__"):
            dictionary = db.dict(name)
            with pytest.raises(ValueError, match="reserved"):
                await dictionary.set("key", {"value": 1})
            with pytest.raises(ValueError, match="reserved"):
                await dictionary.get("key")
            with pytest.raises(ValueError, match="reserved"):
                await dictionary.clear()
        await db.dict("plain").set("key", 1)
        assert await db.dict("plain").get("key") == 1


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("family", "operation", "args"),
    [
        ("dict", "set", ("key", 1)),
        ("list", "push", (1,)),
        ("queue", "put", (1, 0)),
        ("queue", "get", (False,)),
        ("log", "log", (1,)),
        ("blob", "set", ("key", b"value")),
        ("docs", "clear", ()),
        ("vectors", "clear", ()),
        ("sketch", "add", (b"value",)),
        ("graph", "link", ("a", "b", "edge")),
        ("channel", "publish", (1,)),
        ("events", "emit", ("event", 1)),
    ],
)
async def test_mutation_waits_for_peer_internal_lease(
    tmp_path, family, operation, args
):
    path = tmp_path / "mutation.db"
    async with AsyncBeaverDB(path) as first, AsyncBeaverDB(path) as second:
        manager = FACTORIES[family](second, "shared")
        name = f"__internal_lock__{KINDS[family]}__shared"
        if operation == "get":
            await manager.put(1, 0)
        async with first.lock(name):
            mutation = asyncio.create_task(getattr(manager, operation)(*args))
            try:
                # The writer must join the same queue, not merely take a
                # SQLite transaction with unrelated ownership.
                await wait_for(lambda: waiter_rows(path, name) == 2, timeout=1)
                assert not mutation.done()
            finally:
                if not mutation.done() and waiter_rows(path, name) != 2:
                    mutation.cancel()
                    await asyncio.gather(mutation, return_exceptions=True)
        await asyncio.wait_for(mutation, timeout=2)
        assert waiter_rows(path, name) == 0


@pytest.mark.asyncio
async def test_expired_manager_lease_cannot_be_renewed(tmp_path):
    path = tmp_path / "expired.db"
    async with AsyncBeaverDB(path) as first, AsyncBeaverDB(path) as second:
        holder = first.dict("shared")
        peer = second.dict("shared")
        assert await holder.acquire(lock_ttl=0.03)
        await wait_for(lambda: not holder.locked, timeout=1)
        assert await holder.renew() is False
        assert await peer.acquire(block=False)
        await holder.release()
        assert await peer.renew()
        await peer.release()


def test_singleton_keys_preserve_types_and_snapshot_nested_options(tmp_path):
    class Manager:
        def __init__(self, *, db, name, options):
            pass

    db = AsyncBeaverDB(tmp_path / "factory.db")
    options = {"list": [True], "set": {1, "a"}}
    original = db.singleton(Manager, "name", options=options)
    assert (
        db.singleton(Manager, "name", options={"set": {"a", 1}, "list": [True]})
        is original
    )
    assert (
        db.singleton(Manager, "name", options={"list": [1], "set": {1, "a"}})
        is not original
    )
    assert (
        db.singleton(Manager, "name", options={"list": (True,), "set": {1, "a"}})
        is not original
    )
    options["list"].append(False)
    assert db.singleton(Manager, "name", options=options) is not original


@pytest.mark.parametrize("stop", ["cancel", "timeout", "read_only"])
@pytest.mark.asyncio
async def test_expired_lookup_never_deletes_without_the_internal_lease(tmp_path, stop):
    path = tmp_path / "expired.db"
    name = "__internal_lock__dict__shared"
    async with AsyncBeaverDB(path) as writer:
        manager = writer.dict("shared")
        await manager.set("key", "expired")
        with sqlite3.connect(path) as raw:
            raw.execute("UPDATE __beaver_dicts__ SET expires_at=1")

        async with writer.lock(name):
            async with AsyncBeaverDB(path, read_only=stop == "read_only") as reader:
                pending = asyncio.create_task(reader.dict("shared").fetch("key"))
                if stop == "read_only":
                    assert await asyncio.wait_for(pending, 1) is None
                else:
                    try:
                        await wait_for(lambda: waiter_rows(path, name) == 2, timeout=1)
                        if stop == "cancel":
                            pending.cancel()
                            with pytest.raises(asyncio.CancelledError):
                                await pending
                        else:
                            with pytest.raises(TimeoutError):
                                await asyncio.wait_for(asyncio.shield(pending), 7)
                            assert pending.done()
                    finally:
                        if not pending.done():
                            pending.cancel()
                            await asyncio.gather(pending, return_exceptions=True)
                await wait_for(lambda: waiter_rows(path, name) == 1, timeout=1)
                with sqlite3.connect(path) as raw:
                    assert raw.execute(
                        "SELECT count(*) FROM __beaver_dicts__"
                    ).fetchone() == (1,)

        # The task-owned Python pop lease also permits its expired-key cleanup.
        assert await manager.pop("key", "default") == "default"
        with sqlite3.connect(path) as raw:
            assert raw.execute("SELECT count(*) FROM __beaver_dicts__").fetchone() == (
                0,
            )


@pytest.mark.parametrize("wait_timeout", [0.03, 0.5])
@pytest.mark.asyncio
async def test_writer_wait_counts_toward_timeout_but_not_lease_ttl(
    tmp_path, wait_timeout
):
    path = tmp_path / "distinguish-deadlines.db"
    async with AsyncBeaverDB(path) as db:
        with sqlite3.connect(path) as raw:
            raw.execute("BEGIN IMMEDIATE")

            async def acquire():
                lock = db.lock("timing", timeout=wait_timeout, lock_ttl=0.02)
                acquired = await lock.acquire()
                live = lock._acquired
                if acquired:
                    await lock.release()
                return acquired, live

            task = asyncio.create_task(acquire())
            await asyncio.sleep(0.15)
            assert not task.done()
            raw.commit()
        expected = wait_timeout > 0.15
        assert await asyncio.wait_for(task, 1) == (expected, expected)
        assert waiter_rows(path, "timing") == 0
