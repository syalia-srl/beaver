"""Events through the installed wheel: lifecycle, callbacks and transactions."""

import asyncio
import json
import sqlite3
import sys
from pathlib import Path

import pytest
from pydantic import BaseModel

from beaver_spike import (
    AsyncBeaverDB,
    Event,
    EventHandler,
    SessionClosedError,
)

PEER = Path(__file__).with_name("events_peer.py")


class User(BaseModel):
    name: str
    role: str = "user"


async def wait_until(predicate, timeout=5.0, interval=0.005):
    deadline = asyncio.get_running_loop().time() + timeout
    while asyncio.get_running_loop().time() < deadline:
        if predicate():
            return True
        await asyncio.sleep(interval)
    return predicate()


def rows(path):
    with sqlite3.connect(path) as connection:
        return [
            (channel, payload)
            for channel, payload in connection.execute(
                "SELECT channel_name, message_payload FROM __beaver_pubsub_log__"
                " ORDER BY timestamp"
            )
        ]


def test_factory_shape_and_bus_cache(tmp_path):
    db = AsyncBeaverDB(tmp_path / "shape.db")
    with pytest.raises(TypeError, match="non-empty"):
        db.events("")
    with pytest.raises(TypeError, match="non-empty"):
        db.events(1)
    bus = db.events("desk")
    assert db.events("desk") is bus
    assert db.events("desk", model=User) is not bus
    assert bus.topic == "desk"
    assert bus.name == "desk"
    assert bus._listener_count == 0


@pytest.mark.asyncio
async def test_manager_topics_and_on_off(tmp_path):
    async with AsyncBeaverDB(tmp_path / "topics.db") as db:
        managers = [
            (db.dict("x"), "dict:x"),
            (db.list("x"), "list:x"),
            (db.queue("x"), "queue:x"),
            (db.log("x"), "log:x"),
            (db.blob("x"), "blob:x"),
            (db.docs("x"), "documents:x"),
            (db.vectors("x"), "vectors:x"),
            (db.graph("x"), "graph:x"),
            (db.channel("x"), "channel:x"),
            (db.lock("x"), "lock:x"),
            (db.sketch("x"), "sketch:x"),
        ]
        for manager, topic in managers:
            seen = []
            handler = await manager.on(
                "custom", lambda event, seen=seen: seen.append(event.payload)
            )
            assert isinstance(handler, EventHandler)
            assert manager.events.topic == topic
            await manager.events.emit("custom", {"kind": topic})
            assert await wait_until(lambda: seen)
            assert seen == [{"kind": topic}]
            await manager.off("custom", handler._callback)
            await manager.events.emit("custom", {"kind": "again"})
            await asyncio.sleep(0.05)
            assert seen == [{"kind": topic}]


@pytest.mark.asyncio
async def test_typed_manager_on_accepts_mutation_metadata(tmp_path):
    async with AsyncBeaverDB(tmp_path / "mutation.db") as db:
        notes = db.dict("notes", model=User)
        seen = []
        handler = await notes.on("set", lambda event: seen.append(event.payload))
        # An automatic mutation event carries metadata, not the dict's model.
        await notes.events.emit("set", {"key": "alice"})
        assert await wait_until(lambda: seen == [{"key": "alice"}])

        # The manager bus is the untyped bus for its topic; a typed bus on the
        # same name is a different object and keeps its validation.
        assert notes.events is db.events("dict:notes")
        assert notes.events is not db.events("dict:notes", model=User)

        audit = db.events("audit", model=User)
        typed = []
        reported = []
        loop = asyncio.get_running_loop()
        previous = loop.get_exception_handler()
        loop.set_exception_handler(lambda l, context: reported.append(context))
        try:
            await audit.attach("signup", lambda event: typed.append(event.payload.name))
            await audit.emit("signup", {"name": "Ana"})
            assert await wait_until(lambda: typed == ["Ana"])
            await audit.emit("signup", {"key": "alice"})
            assert await wait_until(lambda: reported)
            assert typed == ["Ana"]
        finally:
            loop.set_exception_handler(previous)
        await handler.off()


@pytest.mark.asyncio
async def test_emit_after_bus_close_raises_and_writes_no_rows(tmp_path):
    path = tmp_path / "closed-bus.db"
    db = AsyncBeaverDB(path)
    await db.connect()
    try:
        bus = db.events("closed")
        await bus.attach("go", lambda event: None)
        await bus.emit("go", 1)
        before = rows(path)
        assert len(before) == 1

        await bus.close()
        assert bus._listener_count == 0
        with pytest.raises(SessionClosedError, match="closed"):
            await bus.emit("go", 2)
        with pytest.raises(SessionClosedError, match="closed"):
            await bus.attach("go", lambda event: None)
        assert rows(path) == before
        await bus.close()  # idempotent
    finally:
        await db.close()


@pytest.mark.asyncio
async def test_attach_emit_sync_and_async_typed(tmp_path):
    async with AsyncBeaverDB(tmp_path / "typed.db") as db:
        bus = db.events("signup", model=User)
        seen = []

        def sync(event):
            seen.append(("sync", type(event.payload).__name__, event.payload.name))

        async def asynchronous(event):
            seen.append(("async", type(event.payload).__name__, event.payload.name))

        await bus.attach("signup", sync)
        await bus.attach("signup", asynchronous)
        await bus.emit("signup", {"name": "Ana"})
        assert await wait_until(lambda: len(seen) == 2)
        assert set(seen) == {("sync", "User", "Ana"), ("async", "User", "Ana")}
        assert bus._listener_count == 1


@pytest.mark.asyncio
async def test_duplicate_attach_and_off_idempotence(tmp_path):
    async with AsyncBeaverDB(tmp_path / "identity.db") as db:
        bus = db.events("identity")
        seen = []

        def callback(event):
            seen.append(event.payload)

        first = await bus.attach("go", callback)
        second = await bus.attach("go", callback)
        assert len(bus._callbacks["go"]) == 1
        await bus.emit("go", 1)
        assert await wait_until(lambda: seen)
        assert seen == [1]
        await first.off()
        await first.off()
        await bus.emit("go", 2)
        await asyncio.sleep(0.05)
        assert seen == [1]
        await second.off()
        await bus.emit("go", 3)
        await asyncio.sleep(0.05)
        assert seen == [1]
        assert bus._callbacks["go"] == []

        # An unknown event or callable is a no-op, and a bound method compares
        # equal to a fresh attribute lookup for detach.
        await bus.detach("missing", callback)

        class Holder:
            def __init__(self):
                self.seen = []

            def handler(self, event):
                self.seen.append(event.payload)

        holder = Holder()
        await bus.attach("bound", holder.handler)
        await bus.detach("bound", holder.handler)
        assert bus._callbacks["bound"] == []


@pytest.mark.asyncio
async def test_multiple_handlers_run_in_order_and_survive_self_detach(tmp_path):
    async with AsyncBeaverDB(tmp_path / "order.db") as db:
        bus = db.events("order")
        order = []
        second = {}

        def first(event):
            order.append("first")
            asyncio.get_running_loop().create_task(second["handler"].off())

        def middle(event):
            order.append("middle")

        def last(event):
            order.append("last")

        await bus.attach("go", first)
        await bus.attach("go", middle)
        second["handler"] = await bus.attach("go", last)
        await bus.emit("go", 1)
        assert await wait_until(lambda: len(order) >= 3)
        assert order == ["first", "middle", "last"]
        # The off task runs after the dispatch snapshot; the next event skips
        # only the detached handler.
        await bus.emit("go", 2)
        assert await wait_until(lambda: len(order) >= 5)
        assert order == ["first", "middle", "last", "first", "middle"]


@pytest.mark.asyncio
async def test_attach_then_emit_without_a_sleep_is_deliverable(tmp_path):
    async with AsyncBeaverDB(tmp_path / "ready.db") as db:
        for index in range(100):
            bus = db.events(f"ready-{index}")
            seen = []
            await bus.attach(
                "tick", lambda event, seen=seen: seen.append(event.payload)
            )
            await bus.emit("tick", index)
            assert await wait_until(lambda: seen), f"round {index} missed its event"
            assert seen == [index]


@pytest.mark.asyncio
async def test_no_replay_and_envelope_shape(tmp_path):
    path = tmp_path / "replay.db"
    async with AsyncBeaverDB(path) as db:
        bus = db.events("replay")
        await bus.emit("go", {"before": True})
        seen = []
        await bus.attach("go", lambda event: seen.append(event.payload))
        await asyncio.sleep(0.2)
        assert seen == []
        await bus.emit("go", {"after": True})
        assert await wait_until(lambda: seen)
        assert seen == [{"after": True}]

    stored = rows(path)
    assert [channel for channel, _ in stored] == [
        "__events_replay__",
        "__events_replay__",
    ]
    envelope = json.loads(stored[-1][1])
    assert set(envelope) == {"id", "event", "payload", "timestamp"}
    assert envelope["event"] == "go"
    assert envelope["payload"] == {"after": True}
    assert isinstance(envelope["id"], str) and envelope["id"]
    assert envelope["timestamp"] > 0


@pytest.mark.asyncio
async def test_reentrant_write_and_emit(tmp_path):
    async with AsyncBeaverDB(tmp_path / "reentrant.db") as db:
        bus = db.events("reentrant")
        notes = []
        seen = []

        async def writer(event):
            await db.dict("writes").set(f"k{event.payload}", event.payload)
            notes.append(await db.dict("writes").get(f"k{event.payload}"))

        async def emitter(event):
            seen.append(event.payload)
            if event.payload == 1:
                await bus.emit("nested", 99)

        await bus.attach("write", writer)
        await bus.attach("outer", emitter)
        await bus.attach("nested", lambda event: seen.append(("nested", event.payload)))
        await bus.emit("write", 1)
        await bus.emit("outer", 1)
        assert await wait_until(lambda: len(seen) == 2)
        assert notes == [1]
        assert seen == [1, ("nested", 99)]


@pytest.mark.asyncio
async def test_two_handles_and_two_processes(tmp_path):
    path = tmp_path / "shared.db"
    async with AsyncBeaverDB(path) as writer, AsyncBeaverDB(path) as reader:
        seen = []
        await reader.events("shared").attach(
            "shared", lambda event: seen.append(event.payload)
        )
        await writer.events("shared").emit("shared", "cross-handle")
        assert await wait_until(lambda: seen)
        assert seen == ["cross-handle"]

    # A real second process listens and the parent emits.
    ready, go = tmp_path / "ready", tmp_path / "go"
    child = await asyncio.create_subprocess_exec(
        sys.executable,
        str(PEER),
        "listen",
        str(path),
        str(ready),
        str(go),
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    async with AsyncBeaverDB(path) as db:
        assert await wait_until(ready.exists)
        await db.events("shared").emit("shared", {"from": "parent"})
        go.write_text("go")
    stdout, stderr = await asyncio.wait_for(child.communicate(), 30)
    assert child.returncode == 0, stderr.decode()
    assert json.loads(stdout)["received"] == [{"from": "parent"}]

    ready.unlink()
    go.unlink()
    child = await asyncio.create_subprocess_exec(
        sys.executable,
        str(PEER),
        "emit",
        str(path),
        str(ready),
        str(go),
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    async with AsyncBeaverDB(path) as db:
        seen = []
        await db.events("shared").attach(
            "shared", lambda event: seen.append(event.payload)
        )
        ready.write_text("ready")
        assert await wait_until(lambda: seen, 30)
        assert seen == [{"from": "peer"}]
    stdout, stderr = await asyncio.wait_for(child.communicate(), 30)
    assert child.returncode == 0, stderr.decode()


@pytest.mark.asyncio
async def test_transactions_commit_and_rollback(tmp_path):
    path = tmp_path / "tx.db"
    async with AsyncBeaverDB(path) as db:
        bus = db.events("tx")
        seen = []
        await bus.attach("go", lambda event: seen.append(event.payload))

        async with db.transaction():
            await bus.emit("go", {"state": "uncommitted"})
            await asyncio.sleep(0.15)
            assert seen == []
        assert await wait_until(lambda: seen)
        assert seen == [{"state": "uncommitted"}]

        seen.clear()
        with pytest.raises(RuntimeError):
            async with db.transaction():
                await bus.emit("go", {"state": "rolled-back"})
                raise RuntimeError("rollback")
        await asyncio.sleep(0.2)
        assert seen == []
        assert [json.loads(raw)["payload"]["state"] for _, raw in rows(path)] == [
            "uncommitted"
        ]

        # A bus that must start its listener inside the transaction is
        # refused; registering on an already-live bus is harmless.
        with pytest.raises(Exception, match="inside an open transaction"):
            async with db.transaction():
                await db.events("tx-fresh").attach("go", lambda event: None)


@pytest.mark.asyncio
async def test_close_stops_the_bus_and_refuses_later_use(tmp_path):
    db = AsyncBeaverDB(tmp_path / "close.db")
    await db.connect()
    bus = db.events("close")
    seen = []
    await bus.attach("go", lambda event: seen.append(event.payload))
    await bus.emit("go", 1)
    assert await wait_until(lambda: seen)
    await db.close()
    assert bus._listener_count == 0
    pending = [
        task
        for task in asyncio.all_tasks()
        if task is not asyncio.current_task() and not task.done()
    ]
    assert pending == [], pending
    with pytest.raises(SessionClosedError):
        await bus.emit("go", 2)
    with pytest.raises(SessionClosedError):
        await bus.attach("go", lambda event: None)
    await bus.close()  # idempotent


@pytest.mark.asyncio
async def test_callback_failure_is_isolated_and_reported(tmp_path):
    async with AsyncBeaverDB(tmp_path / "failure.db") as db:
        loop = asyncio.get_running_loop()
        reported = []
        previous = loop.get_exception_handler()
        loop.set_exception_handler(lambda l, context: reported.append(context))
        try:
            bus = db.events("failure")
            seen = []

            def bad(event):
                raise RuntimeError("sync boom")

            async def bad_async(event):
                raise RuntimeError("async boom")

            await bus.attach("go", bad)
            await bus.attach("go", bad_async)
            await bus.attach("go", lambda event: seen.append(event.payload))
            await bus.emit("go", 1)
            assert await wait_until(lambda: seen == [1])
            assert len(reported) >= 2
            assert any("sync boom" in str(item["exception"]) for item in reported)
            assert any("async boom" in str(item["exception"]) for item in reported)
            assert bus._listener_count == 1
            await bus.emit("go", 2)
            assert await wait_until(lambda: seen == [1, 2])
        finally:
            loop.set_exception_handler(previous)


@pytest.mark.asyncio
async def test_malformed_and_invalid_typed_envelopes_do_not_kill_the_bus(tmp_path):
    async with AsyncBeaverDB(tmp_path / "bad.db") as db:
        loop = asyncio.get_running_loop()
        reported = []
        previous = loop.get_exception_handler()
        loop.set_exception_handler(lambda l, context: reported.append(context))
        try:
            bus = db.events("bad", model=User)
            seen = []
            await bus.attach("signup", lambda event: seen.append(event.payload.name))
            await bus.emit("signup", {"name": "Ana"})
            assert await wait_until(lambda: seen == ["Ana"])
            await bus.emit("signup", {"wrong": True})
            await asyncio.sleep(0.1)
            assert seen == ["Ana"]
            # A raw row that is not an envelope is consumed and reported.
            await db.channel("__events_bad__").publish({"event": "bare"})
            await asyncio.sleep(0.1)
            await bus.emit("signup", {"name": "Bea"})
            assert await wait_until(lambda: seen == ["Ana", "Bea"])
            assert len(reported) >= 2
            assert bus._listener_count == 1
        finally:
            loop.set_exception_handler(previous)


@pytest.mark.asyncio
async def test_bus_survives_its_transient_manager_handle(tmp_path):
    async with AsyncBeaverDB(tmp_path / "lifetime.db") as db:
        seen = []
        handle = db.dict("lifetime")
        await handle.on("go", lambda event: seen.append(event.payload))
        del handle
        await db.dict("lifetime").events.emit("go", 1)
        assert await wait_until(lambda: seen == [1])
