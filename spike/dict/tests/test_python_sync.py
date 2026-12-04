import asyncio
import gc
import importlib.util
import sqlite3
import threading
import weakref
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

from beaver import (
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
    try:
        from beaver.client import BeaverClient

        remote = connect("https://example.invalid", sync=True)
    except ModuleNotFoundError:
        pass  # the base wheel has no remote extra
    else:
        assert isinstance(remote, BeaverClient)
        remote.close()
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


def test_joined_callers_retire_while_database_is_open():
    with BeaverDB(":memory:") as db:
        reactor = db._reactor
        entries = db.dict("callers")
        refs = []
        for i in range(24):
            caller = threading.Thread(target=entries.set, args=(str(i), i), daemon=True)
            refs.append(weakref.ref(caller))
            caller.start()
            caller.join(2)
            assert not caller.is_alive()
        del caller

        async def retired():
            async with asyncio.timeout(2):
                while len(reactor.workers) != 1 or len(asyncio.all_tasks()) != 2:
                    await asyncio.sleep(0.01)

        asyncio.run_coroutine_threadsafe(retired(), reactor.loop).result(3)
        gc.collect()
        assert all(ref() is None for ref in refs)
        assert entries.count() == len(refs)


@pytest.mark.parametrize("recover_by_closing", [False, True])
def test_abandoned_nested_scopes_rollback(tmp_path, recover_by_closing):
    path = tmp_path / "abandoned.db"
    db = BeaverDB(path, connection_timeout=0.1)
    reactor = db._reactor
    entries = db.dict("entries")
    scopes = [db.transaction(), db.transaction()]
    published = []

    def abandon():
        scopes[0].__enter__()
        entries["outer"] = 1
        scopes[1].__enter__()
        entries["inner"] = 2
        published.append(db.connection.execute("select 1 union all select 2"))

    caller = threading.Thread(target=abandon, daemon=True)
    caller.start()
    caller.join(2)
    assert not caller.is_alive() and len(published) == 1
    try:
        if not recover_by_closing:
            with db.transaction(timeout=1):
                assert not list(entries.items())
                entries["recovered"] = 3
            with pytest.raises(sqlite3.ProgrammingError, match="closed cursor"):
                published[0].fetchone()
            with pytest.raises(SessionClosedError):
                scopes[1].__exit__(None, None, None)
            assert entries["recovered"] == 3
        db.close()
        assert reactor.loop.is_closed() and not reactor.thread.is_alive()
    finally:
        # Clean up the intentionally abandoned scope even on the red wheel.
        if reactor.thread.is_alive():

            async def finish_orphans():
                owners = tuple(db._async_db._scopes)
                for owner in owners:
                    owner.cancel()
                await asyncio.gather(*owners, return_exceptions=True)

            asyncio.run_coroutine_threadsafe(finish_orphans(), reactor.loop).result(2)
            db.close()

    with BeaverDB(path) as reopened:
        assert dict(reopened.dict("entries").items()) == (
            {} if recover_by_closing else {"recovered": 3}
        )


def test_sql_properties_affect_rows_and_validate():
    with BeaverDB(":memory:") as db:
        connection = db.connection
        original = connection.execute("select 1 as one")

        def factory(_, row):
            assert threading.current_thread() is db._reactor.thread
            return ("connection", *row)

        connection.row_factory = factory
        assert original.fetchone()["one"] == 1
        original.close()
        assert callable(connection.row_factory)
        with pytest.raises(TypeError):
            connection.row_factory = 42
        with connection.execute(
            "select 1 union all select 2 union all select 3"
        ) as cursor:
            assert cursor.row_factory is connection.row_factory
            cursor.arraysize = 2
            with pytest.raises(ValueError):
                cursor.arraysize = -1
            assert cursor.arraysize == 2
            assert cursor.fetchmany() == [("connection", 1), ("connection", 2)]
            cursor.row_factory = None
            with pytest.raises(TypeError):
                cursor.row_factory = 42
            with pytest.raises(AttributeError):
                cursor.description = None
            assert cursor.fetchone() == (3,)
        with pytest.raises(sqlite3.ProgrammingError, match="closed cursor"):
            cursor.fetchone()
        with connection.execute("select 4") as another:
            iterator = iter(another)
            assert next(iterator) == ("connection", 4)
            assert list(iterator) == list(iterator) == []
            another.execute("select 5")
            assert list(iterator) == []
            assert list(another) == [("connection", 5)]
    with pytest.raises(SessionClosedError):
        connection.row_factory = None
    with pytest.raises(SessionClosedError):
        cursor.arraysize = 1


def test_external_loop_transaction_keeps_task_and_leaves_loop_running():
    loop = asyncio.new_event_loop()
    ready = threading.Event()
    loop.call_soon(ready.set)
    thread = threading.Thread(target=loop.run_forever, daemon=True)
    thread.start()
    assert ready.wait(2)

    def run(coro):
        return asyncio.run_coroutine_threadsafe(coro, loop).result(2)

    db = run(AsyncBeaverDB(":memory:").connect())
    bridge = BeaverBridge(db, loop)

    async def verify_loop():
        with pytest.raises(RuntimeError, match="own reactor"):
            bridge.dict("reentry")
        assert asyncio.all_tasks() == {asyncio.current_task()}

    try:
        entries = bridge.dict("entries")
        context = bridge.transaction(timeout=0.1)
        with context:
            entries["commit"] = 1
            with bridge.transaction():
                entries["nested"] = 2
        with pytest.raises(LookupError, match="rollback"):
            with context:
                entries["discard"] = 3
                raise LookupError("rollback")
        assert dict(entries.items()) == {"commit": 1, "nested": 2}
        bridge.close()
        run(verify_loop())
        assert not loop.is_closed() and thread.is_alive()
    finally:
        run(db.close())
        loop.call_soon_threadsafe(loop.stop)
        thread.join(2)
        assert not thread.is_alive()
        loop.close()


@pytest.mark.parametrize("entry", ["context", "bound"])
def test_external_bridge_close_retires_abandoned_transaction(tmp_path, entry):
    path = tmp_path / f"external-abandoned-{entry}.db"
    loop = asyncio.new_event_loop()
    ready = threading.Event()
    loop.call_soon(ready.set)
    thread = threading.Thread(target=loop.run_forever, daemon=True)
    thread.start()
    assert ready.wait(2)

    def run(coro):
        return asyncio.run_coroutine_threadsafe(coro, loop).result(5)

    db = run(AsyncBeaverDB(path).connect())
    bridge = BeaverBridge(db, loop)
    entries = bridge.dict("entries")

    def abandon():
        scopes = [bridge.transaction(timeout=1), bridge.transaction()]
        scopes[0].__enter__()
        entries["outer"] = 1
        scopes[1].__enter__()
        entries["inner"] = 2

    caller = threading.Thread(target=abandon, daemon=True)
    try:
        if entry == "context":
            with bridge:
                caller.start()
                caller.join(3)
        else:
            close = bridge.close  # bind before the abandoning caller exits
            caller.start()
            caller.join(3)
            close()
        assert not caller.is_alive()
        assert db._db is None

        async def pending():
            return [
                task
                for task in asyncio.all_tasks()
                if task is not asyncio.current_task()
            ]

        assert run(pending()) == []
        assert not bridge._reactor.workers and not bridge._reactor.retiring
        assert not db._orphan_rollbacks
        assert not loop.is_closed() and thread.is_alive()
    finally:
        if thread.is_alive():
            loop.call_soon_threadsafe(loop.stop)
            thread.join(2)
        if not loop.is_closed():
            loop.close()

    with BeaverDB(path) as reopened:
        assert dict(reopened.dict("entries").items()) == {}
