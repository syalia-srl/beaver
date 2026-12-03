import asyncio
import importlib.util
import threading
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

from beaver_spike import (
    AsyncBeaverDB,
    BeaverBridge,
    BeaverDB,
    BeaverReadOnlyError,
    SessionClosedError,
    TransactionTimeoutError,
    connect,
)


def test_existing_sync_consumer():
    path = Path(__file__).resolve().parents[3] / "tests/integration/test_sync.py"
    spec = importlib.util.spec_from_file_location("released_sync_smoke", path)
    smoke = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(smoke)
    with BeaverDB(":memory:") as db:
        smoke.test_sync_smoke_all_managers(db)


def test_factory_options_and_closed_lifecycle(tmp_path):
    path = tmp_path / "sync.db"
    with connect(path) as db:
        assert db.synchronous() == 1
        db.blob("data", None).put("key", b"value")
        with db.lock("lock", ttl=3):
            pass
        sketch = db.sketch("set", 200, 0.02)
        sketch.add("key")
        assert "key" in sketch
        saved = db.dict("saved")
    db.close()
    with pytest.raises(SessionClosedError):
        saved.get("key")
    with pytest.raises(SessionClosedError):
        db.dict("saved")
    with BeaverDB(path, read_only=True) as db:
        assert db.blob("data").get("key") == b"value"
        with pytest.raises(BeaverReadOnlyError):
            db.blob("data").put("other", b"no")
    with BeaverDB(path, pragma_synchronous=True) as db:
        assert db.synchronous() == 2
    assert isinstance(connect(path, sync=False), AsyncBeaverDB)
    with pytest.raises(ValueError, match="local"):
        connect("https://example.com")
    with pytest.raises(ValueError, match="options"):
        BeaverDB(path, pragma_wal=False)


def test_nested_transactions_and_cross_handle_exchange(tmp_path):
    path = tmp_path / "exchange.db"

    async def exchange():
        async with AsyncBeaverDB(path) as peer:
            manager = peer.dict("items")
            assert await manager.get("outer") == 1
            assert await manager.get("inner") == 2
            assert not await manager.contains("aborted-inner")
            assert not await manager.contains("aborted")
            await manager.set("async", 2)

    with (
        BeaverDB(path, connection_timeout=0.1) as db,
        ThreadPoolExecutor(max_workers=1) as other,
    ):
        manager = db.dict("items")
        with db.transaction():
            manager["outer"] = 1
            with pytest.raises(LookupError):
                with db.transaction():
                    manager["inner"] = 2
                    raise LookupError("caught by outer scope")
            with pytest.raises(RuntimeError, match="active transactions"):
                db.close()
            with db.transaction():
                with manager.batched() as batch:
                    batch.set("committed", 3)

            # Other threads use their own task and never inherit this scope.
            def start_other_transaction():
                with db.transaction(timeout=0.02):
                    pytest.fail("another thread entered a busy transaction")

            with pytest.raises(TransactionTimeoutError):
                other.submit(start_other_transaction).result(timeout=3)
        assert manager["committed"] == 3
        with pytest.raises(LookupError):
            with db.transaction():
                manager["aborted"] = 4
                raise LookupError("abort root")
        asyncio.run(exchange())
        assert manager["async"] == 2


def test_context_iterators_events_and_reentrancy():
    with BeaverDB(":memory:") as db:
        entries = db.dict("entries")
        entries["a"] = 1
        entries["b"] = 2
        iterator = entries.items()
        assert next(iterator) == ("a", 1)
        iterator.close()
        assert list(iterator) == []
        assert dict(entries.items()) == {"a": 1, "b": 2}
        documents = db.docs("documents")
        documents.index(body={"name": "a"})
        assert len(documents.query().fts("a").limit(1).execute()) == 1
        with db.connection.execute("select 1 as one") as cursor:
            assert cursor.fetchone()["one"] == 1
        with pytest.raises(KeyError):
            entries["missing"]

        bus = entries.events
        delivered = threading.Event()
        removed = []
        first = entries.on("event", removed.append)
        first.off()
        first.off()
        second = bus.attach("event", removed.append)
        second.off()

        def callback(_):
            with pytest.raises(RuntimeError, match="own reactor"):
                entries.get("a")
            delivered.set()

        bus.attach("event", callback)
        bus.emit("event", None)
        assert delivered.wait(2)
        assert removed == []


def test_inherited_lifecycle_and_batch_rollback():
    with BeaverDB(":memory:") as db:
        manager = db.dict("resources")
        assert not manager.locked
        assert manager.acquire(timeout=1)
        assert manager.locked and manager.renew()
        manager.release()
        assert not manager.locked
        with manager as entered:
            assert entered is manager and entered.locked
        assert not manager.locked
        assert manager.cache.stats().hits == 0
        with manager.connection.execute("select 1") as cursor:
            assert tuple(cursor.fetchone()) == (1,)
        with pytest.raises(ValueError):
            with manager.batched() as batch:
                batch["discard"] = 1
                raise ValueError("discard batch")
        assert "discard" not in manager


def test_teardown_cancels_listener_callbacks_and_reactor_calls(tmp_path):
    threads = set(threading.enumerate())
    with pytest.raises(ValueError):
        BeaverDB(tmp_path / "missing", sealed=True)
    db = BeaverDB(":memory:")
    bridge = db._bridge
    callback_canceled = threading.Event()
    callback_started = threading.Event()
    operation_canceled = threading.Event()
    started = threading.Event()

    async def waiting():
        started.set()
        try:
            await asyncio.Future()
        finally:
            operation_canceled.set()

    async def callback(_):
        callback_started.set()
        try:
            await asyncio.Future()
        finally:
            callback_canceled.set()

    bus = db.events("teardown")
    bus.attach("pending", callback)
    bus.emit("pending", None)
    assert callback_started.wait(2)
    with ThreadPoolExecutor(max_workers=1) as pool:
        pending = pool.submit(bridge._run, waiting)
        assert started.wait(2)
        db.close()
        with pytest.raises(asyncio.CancelledError):
            pending.result(timeout=2)
    assert callback_canceled.is_set() and operation_canceled.is_set()
    assert db._reactor.loop.is_closed()
    assert not db._reactor.thread.is_alive()
    assert set(threading.enumerate()) <= threads


def test_bridge_on_running_loop():
    with BeaverDB(":memory:") as db:

        class Example:
            async def fail(self):
                raise ValueError("forwarded")

            async def cancel(self):
                raise asyncio.CancelledError("forwarded")

        bridge = BeaverBridge(Example(), db._reactor.loop)
        with pytest.raises(ValueError, match="forwarded"):
            bridge.fail()
        with pytest.raises(asyncio.CancelledError, match="forwarded"):
            bridge.cancel()


@pytest.mark.asyncio
async def test_sync_calls_from_an_event_loop():
    with BeaverDB(":memory:") as db:
        manager = db.dict("shared")
        await asyncio.to_thread(manager.set, "thread", 1)
        assert manager["thread"] == 1
