"""Automatic mutation events through the 3.0 wheel and against installed 2.5."""

import asyncio
import base64
import io
import json
import os
import sqlite3
import sys
from pathlib import Path

import pytest

from pydantic import BaseModel

from beaver_spike import AsyncBeaverDB, Document


REFERENCE = Path(__file__).with_name("events_exchange_25.py")
PY25 = os.environ.get("REFERENCE_PYTHON")
needs_25 = pytest.mark.skipif(
    not PY25, reason="set REFERENCE_PYTHON to beaver-db==2.5.0"
)


LOAD_DUMPS = {
    "dict": {
        "metadata": {"type": "Dict", "name": "x", "count": 2},
        "items": [{"key": "a", "value": 1}, {"key": "b", "value": 2}],
    },
    "list": {
        "metadata": {"type": "List", "name": "x", "count": 2},
        "items": ["a", "b"],
    },
    "queue": {
        "metadata": {"type": "Queue", "name": "x", "count": 2},
        "items": [
            {"priority": 1.0, "timestamp": 10.0, "data": {"a": 1}},
            {"priority": 2.0, "timestamp": 11.0, "data": {"b": 2}},
        ],
    },
    "log": {
        "metadata": {"type": "Log", "name": "x", "count": 2},
        "items": [
            {"timestamp": 10.0, "data": {"a": 1}},
            {"timestamp": 11.0, "data": {"b": 2}},
        ],
    },
    "blob": {
        "metadata": {"type": "BlobStore", "name": "x", "count": 2},
        "items": [
            {
                "key": "a",
                "metadata": None,
                "size": 1,
                "payload": base64.b64encode(b"1").decode(),
            },
            {
                "key": "b",
                "metadata": None,
                "size": 1,
                "payload": base64.b64encode(b"2").decode(),
            },
        ],
    },
    "docs": {
        "metadata": {"type": "Documents", "name": "x", "count": 2},
        "items": [
            {"id": "a", "body": {"text": "one"}},
            {"id": "b", "body": {"text": "two"}},
        ],
    },
}

LOAD_EVENTS = {
    "dict": ("set", "clear"),
    "list": ("push", "clear"),
    "queue": ("put",),
    "log": ("log", "clear"),
    "blob": ("put", "clear"),
    "docs": ("index",),
}

LOAD_EXPECTED = {
    "dict": [
        {"event": "clear", "payload": {}},
        {"event": "set", "payload": {"key": "a"}},
        {"event": "set", "payload": {"key": "b"}},
    ],
    "list": [
        {"event": "clear", "payload": {}},
        {"event": "push", "payload": {}},
        {"event": "push", "payload": {}},
    ],
    "queue": [
        {"event": "put", "payload": {}},
        {"event": "put", "payload": {}},
    ],
    "log": [
        {"event": "clear", "payload": {}},
        {"event": "log", "payload": {"data": {"a": 1}}},
        {"event": "log", "payload": {"data": {"b": 2}}},
    ],
    "blob": [
        {"event": "clear", "payload": {}},
        {"event": "put", "payload": {"key": "a"}},
        {"event": "put", "payload": {"key": "b"}},
    ],
    "docs": [
        {"event": "index", "payload": {}},
        {"event": "index", "payload": {}},
    ],
}


class Entry(BaseModel):
    n: int


def topic(kind):
    return "documents" if kind == "docs" else kind


async def load_all(db):
    for kind, document in LOAD_DUMPS.items():
        manager = getattr(db, kind)("x")
        _ = manager.events
        await manager.load(io.StringIO(json.dumps(document)), strategy="overwrite")


def pubsub(path):
    with sqlite3.connect(path) as connection:
        return [
            (channel, json.loads(payload))
            for channel, payload in connection.execute(
                "SELECT channel_name, message_payload FROM __beaver_pubsub_log__"
                " WHERE channel_name LIKE '__events_%' ORDER BY timestamp"
            )
        ]


def inject_event_failure(path, topic, event, action="ABORT"):
    """Fault-inject an event-only insert from outside the library.

    The channel schema refuses triggers at connect time (a released file has
    none), so the test adds one after the database is live. This is the public
    SQLite boundary: the manager sees only the statement failure.
    """
    topic = topic.replace("'", "''")
    event = event.replace("'", "''")
    with sqlite3.connect(path) as connection:
        connection.execute(
            f"""CREATE TRIGGER inject_event_failure
                BEFORE INSERT ON __beaver_pubsub_log__
                WHEN NEW.channel_name = '__events_{topic}__'
                 AND instr(NEW.message_payload, '\"event\":\"{event}\"') > 0
                BEGIN SELECT RAISE({action}, 'injected event failure'); END"""
        )


async def wait_until(predicate, timeout=5.0, interval=0.005):
    deadline = asyncio.get_running_loop().time() + timeout
    while asyncio.get_running_loop().time() < deadline:
        if predicate():
            return True
        await asyncio.sleep(interval)
    return predicate()


async def spawn_reference(action, path, ready, go, *extra):
    return await asyncio.create_subprocess_exec(
        PY25,
        str(REFERENCE),
        action,
        str(path),
        str(ready),
        str(go),
        *extra,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )


@pytest.mark.asyncio
async def test_manager_on_receives_each_released_event(tmp_path):
    cases = [
        ("dict", "set", lambda m: m.set("a", 1), {"key": "a"}),
        ("list", "push", lambda m: m.push("a"), {}),
        ("queue", "put", lambda m: m.put({"x": 1}, 1), {}),
        ("log", "log", lambda m: m.log({"x": 1}), {"data": {"x": 1}}),
        ("blob", "put", lambda m: m.put("k", b"one"), {"key": "k"}),
        ("docs", "index", lambda m: m.index(id="x", body={"text": "hi"}), {}),
        ("vectors", "set", lambda m: m.set("a", [1.0, 0.0]), {"id": "a"}),
        (
            "graph",
            "link",
            lambda m: m.link("a", "b", "l"),
            {"source": "a", "target": "b", "label": "l"},
        ),
        ("channel", "publish", lambda m: m.publish({"x": 1}), {"payload": {"x": 1}}),
    ]
    async with AsyncBeaverDB(tmp_path / "on.db") as db:
        for kind, event, mutate, payload in cases:
            manager = getattr(db, kind)("x")
            seen = []
            handler = await manager.on(
                event, lambda e, seen=seen: seen.append(e.payload)
            )
            await mutate(manager)
            assert await wait_until(lambda: seen), (kind, event)
            assert seen == [payload], (kind, event, seen)
            await handler.off()
            await mutate(manager)
            await asyncio.sleep(0.05)
            assert seen == [payload], (kind, event, seen)


@pytest.mark.asyncio
async def test_manager_off_removes_before_the_next_mutation(tmp_path):
    async with AsyncBeaverDB(tmp_path / "off.db") as db:
        manager = db.dict("d")
        seen = []
        callback = lambda e: seen.append(e.payload)
        handler = await manager.on("set", callback)
        await manager.set("a", 1)
        assert await wait_until(lambda: seen)
        await manager.off("set", callback)
        await manager.set("b", 2)
        await asyncio.sleep(0.1)
        assert seen == [{"key": "a"}]
        await handler.off()


@pytest.mark.asyncio
async def test_no_bus_writes_no_row_and_a_created_bus_writes_one(tmp_path):
    path = tmp_path / "bus.db"
    async with AsyncBeaverDB(path) as db:
        manager = db.dict("d")
        await manager.set("a", 1)
        assert pubsub(path) == []
        _ = manager.events  # 2.5's activation boundary, no callback needed
        await manager.set("a", 1)
    rows = pubsub(path)
    assert [event["event"] for _, event in rows] == ["set"]
    assert rows[0][1]["payload"] == {"key": "a"}


@pytest.mark.asyncio
async def test_duplicates_match_the_released_compositions(tmp_path):
    path = tmp_path / "dup.db"
    async with AsyncBeaverDB(path) as db:
        blob = db.blob("b")
        seen = []
        await blob.on("put", lambda e: seen.append(("put", e.payload)))
        await blob.on("set", lambda e: seen.append(("set", e.payload)))
        await blob.set("k", b"one")
        assert await wait_until(lambda: len(seen) == 2)
        assert seen == [("put", {"key": "k"}), ("set", {"key": "k"})]

        listed = db.list("l")
        order = []
        for event in ("push", "prepend", "insert"):
            await listed.on(event, lambda e, event=event: order.append(event))
        await listed.insert(0, "a")
        assert await wait_until(lambda: len(order) == 2)
        assert order == ["prepend", "insert"]
        await listed.insert(5, "b")
        assert await wait_until(lambda: len(order) == 4)
        assert order == ["prepend", "insert", "push", "insert"]

        docs = db.docs("d")
        targets = []
        await docs.on("drop", lambda e: targets.append(e.payload["target"]))
        doc = await docs.index(id="x", body={"text": "hi"})
        await docs.drop(doc)
        assert await wait_until(lambda: targets)
        assert targets == [str(doc)]


@pytest.mark.asyncio
async def test_failed_calls_write_nothing(tmp_path):
    path = tmp_path / "failed.db"
    async with AsyncBeaverDB(path) as db:
        manager = db.dict("d")
        _ = manager.events
        with pytest.raises(KeyError):
            await manager.delete("missing")
        listed = db.list("l")
        _ = listed.events
        with pytest.raises(IndexError):
            await listed.delete(0)
        blob = db.blob("b")
        _ = blob.events
        with pytest.raises(KeyError):
            await blob.delete("missing")
    assert pubsub(path) == []


@pytest.mark.asyncio
async def test_batch_scopes_emit_nothing(tmp_path):
    path = tmp_path / "batch.db"
    async with AsyncBeaverDB(path) as db:
        dictionary = db.dict("d")
        _ = dictionary.events
        async with dictionary.batched() as batch:
            batch.set("a", 1)
            batch.set("b", 2)
        listed = db.list("l")
        _ = listed.events
        async with listed.batched() as batch:
            batch.push("a")
            batch.push("b")
        blob = db.blob("b")
        _ = blob.events
        async with blob.batched() as batch:
            batch.put("a", b"one")
        log = db.log("l")
        _ = log.events
        async with log.batched() as batch:
            batch.log({"x": 1})
        docs = db.docs("d")
        _ = docs.events
        async with docs.batched() as batch:
            batch.index(id="a", body={"text": "one"})
    assert pubsub(path) == []


@pytest.mark.asyncio
async def test_transaction_commit_and_rollback(tmp_path):
    path = tmp_path / "tx.db"
    async with AsyncBeaverDB(path) as db:
        manager = db.dict("d")
        seen = []
        await manager.on("set", lambda e: seen.append(e.payload))
        async with db.transaction():
            await manager.set("a", 1)
            await asyncio.sleep(0.15)
            assert seen == []
        assert await wait_until(lambda: seen)
        assert seen == [{"key": "a"}]
        assert pubsub(path)[0][1]["payload"] == {"key": "a"}

        seen.clear()
        with pytest.raises(RuntimeError):
            async with db.transaction():
                await manager.set("b", 2)
                raise RuntimeError("rollback")
        await asyncio.sleep(0.2)
        assert seen == []
    assert len(pubsub(path)) == 1


@pytest.mark.asyncio
async def test_two_handles_on_one_file(tmp_path):
    path = tmp_path / "handles.db"
    async with AsyncBeaverDB(path) as writer, AsyncBeaverDB(path) as reader:
        seen = []
        await reader.dict("d").on("set", lambda e: seen.append(e.payload))
        await writer.dict("d").set("a", 1)
        assert pubsub(path) == []
        _ = writer.dict("d").events  # the writer's process must have the bus open
        await writer.dict("d").set("b", 2)
        assert await wait_until(lambda: seen)
        assert seen == [{"key": "b"}]


@pytest.mark.asyncio
@needs_25
async def test_installed_25_receives_a_wheel_automatic_event(tmp_path):
    path, ready, go = tmp_path / "a.db", tmp_path / "ready", tmp_path / "go"
    child = await spawn_reference("auto-listen", path, ready, go)
    async with AsyncBeaverDB(path) as db:
        assert await wait_until(ready.exists)
        db.events("dict:x")
        await db.dict("x").set("k", {"n": 1})
    go.write_text("go")
    stdout, stderr = await asyncio.wait_for(child.communicate(), 30)
    assert child.returncode == 0, stderr.decode()
    assert json.loads(stdout)["received"] == [{"event": "set", "payload": {"key": "k"}}]


@pytest.mark.asyncio
@needs_25
async def test_wheel_receives_an_installed_25_automatic_event(tmp_path):
    path, ready, go = tmp_path / "b.db", tmp_path / "ready", tmp_path / "go"
    async with AsyncBeaverDB(path) as db:
        seen = []
        await db.dict("x").on(
            "set", lambda e: seen.append({"event": e.event, "payload": e.payload})
        )
        child = await spawn_reference("auto-write", path, ready, go)
        assert await wait_until(ready.exists)
        go.write_text("go")
        assert await wait_until(lambda: seen)
        assert seen == [{"event": "set", "payload": {"key": "k"}}]
    stdout, stderr = await asyncio.wait_for(child.communicate(), 30)
    assert child.returncode == 0, stderr.decode()


@pytest.mark.asyncio
@needs_25
async def test_installed_25_writer_without_a_bus_delivers_nothing(tmp_path):
    path, ready, go = tmp_path / "c.db", tmp_path / "ready", tmp_path / "go"
    async with AsyncBeaverDB(path) as db:
        seen = []
        await db.dict("x").on("set", lambda e: seen.append(e.payload))
        child = await spawn_reference("auto-write", path, ready, go, "1")
        assert await wait_until(ready.exists)
        go.write_text("go")
        stdout, stderr = await asyncio.wait_for(child.communicate(), 30)
        assert child.returncode == 0, stderr.decode()
        await asyncio.sleep(0.7)
        assert seen == []
        assert pubsub(path) == []


@pytest.mark.asyncio
@needs_25
async def test_wheel_writer_without_a_bus_delivers_nothing(tmp_path):
    path, ready, go = tmp_path / "d.db", tmp_path / "ready", tmp_path / "go"
    child = await spawn_reference("auto-listen", path, ready, go)
    async with AsyncBeaverDB(path) as db:
        assert await wait_until(ready.exists)
        await db.dict("x").set("k", {"n": 1})  # no db.events / manager.events
    go.write_text("go")
    await asyncio.sleep(0.8)
    assert child.returncode is None, "the 2.5 listener ended before its timeout"
    child.terminate()
    await child.wait()
    assert pubsub(path) == []


@pytest.mark.asyncio
async def test_load_events_follow_the_released_matrix(tmp_path):
    path = tmp_path / "load-matrix.db"
    async with AsyncBeaverDB(path) as db:
        await load_all(db)
    rows = pubsub(path)
    for kind, expected in LOAD_EXPECTED.items():
        channel = f"__events_{topic(kind)}:x__"
        received = [
            {"event": event["event"], "payload": event["payload"]}
            for name, event in rows
            if name == channel
        ]
        assert received == expected, (kind, received)


@pytest.mark.asyncio
async def test_load_events_use_the_plain_payload_with_a_typed_manager(tmp_path):
    async with AsyncBeaverDB(tmp_path / "load-typed.db") as db:
        # 2.5's typed manager bus validates payloads against the manager model,
        # which the released automatic payloads do not carry. Attach the cached
        # callback to an untyped bus so the typed load path itself is exercised
        # and the payload stays the plain released one.
        dictionary = db.dict("d", model=Entry)
        seen = []
        await db.events("dict:d").attach(
            "set", lambda event: seen.append(event.payload)
        )
        await dictionary.load(
            io.StringIO('{"items":[{"key":"a","value":{"n":1}}]}'),
            strategy="overwrite",
        )
        assert await wait_until(lambda: seen == [{"key": "a"}]), seen

        log = db.log("l", model=Entry)
        logged = []
        await db.events("log:l").attach(
            "log", lambda event: logged.append(event.payload)
        )
        await log.load(
            io.StringIO('{"items":[{"timestamp":1.0,"data":{"n":2}}]}'),
            strategy="overwrite",
        )
        assert await wait_until(lambda: logged == [{"data": {"n": 2}}]), logged


@pytest.mark.asyncio
async def test_load_without_a_bus_and_a_rolled_back_load_emit_nothing(tmp_path):
    path = tmp_path / "load-cold.db"
    async with AsyncBeaverDB(path) as db:
        cold = db.dict("cold")
        await cold.load(
            io.StringIO('{"items":[{"key":"a","value":1}]}'), strategy="overwrite"
        )
        assert pubsub(path) == []
        assert await cold.count() == 1

        rolled = db.dict("rolled")
        _ = rolled.events
        with pytest.raises(RuntimeError):
            async with db.transaction():
                await rolled.load(
                    io.StringIO('{"items":[{"key":"a","value":1}]}'),
                    strategy="overwrite",
                )
                raise RuntimeError("rollback")
        assert pubsub(path) == []
        assert await rolled.count() == 0


@pytest.mark.asyncio
async def test_a_malformed_load_publishes_nothing_for_every_manager(tmp_path):
    path = tmp_path / "load-bad.db"
    malformed = '{"items":['
    async with AsyncBeaverDB(path) as db:
        for kind in LOAD_DUMPS:
            manager = getattr(db, kind)("x")
            _ = manager.events
            with pytest.raises(Exception):
                await manager.load(io.StringIO(malformed), strategy="overwrite")
            assert await manager.count() == 0
    assert pubsub(path) == []


@pytest.mark.asyncio
async def test_event_only_failure_commits_the_mutation(tmp_path):
    path = tmp_path / "event-failure.db"
    async with AsyncBeaverDB(path) as db:
        manager = db.dict("d")
        _ = manager.events
        inject_event_failure(path, "dict:d", "set")
        # 2.5 swallowed a failed automatic emit; the mutation still committed.
        await manager.set("a", {"n": 1})
        assert await manager.get("a") == {"n": 1}
    assert pubsub(path) == []


@pytest.mark.asyncio
async def test_deleting_an_absent_vector_emits_the_released_event(tmp_path):
    path = tmp_path / "load-vector.db"
    async with AsyncBeaverDB(path) as db:
        vectors = db.vectors("v")
        _ = vectors.events
        await vectors.delete("missing")
    rows = pubsub(path)
    assert [(event["event"], event["payload"]) for _, event in rows] == [
        ("delete", {"id": "missing"})
    ]


@pytest.mark.asyncio
@needs_25
async def test_installed_25_receives_wheel_load_events(tmp_path):
    path, ready, go = tmp_path / "load-a.db", tmp_path / "ready", tmp_path / "go"
    child = await spawn_reference("load-listen", path, ready, go)
    async with AsyncBeaverDB(path) as db:
        assert await wait_until(ready.exists)
        await load_all(db)
    go.write_text("go")
    stdout, stderr = await asyncio.wait_for(child.communicate(), 30)
    assert child.returncode == 0, stderr.decode()
    assert json.loads(stdout)["received"] == LOAD_EXPECTED


@pytest.mark.asyncio
@needs_25
async def test_wheel_receives_installed_25_load_events(tmp_path):
    path, ready, go = tmp_path / "load-b.db", tmp_path / "ready", tmp_path / "go"
    async with AsyncBeaverDB(path) as db:
        seen = {kind: [] for kind in LOAD_DUMPS}
        for kind in LOAD_DUMPS:
            manager = getattr(db, kind)("x")
            for event_name in LOAD_EVENTS[kind]:
                await manager.on(
                    event_name,
                    lambda event, kind=kind: seen[kind].append(
                        {"event": event.event, "payload": event.payload}
                    ),
                )
        child = await spawn_reference("load-write", path, ready, go)
        assert await wait_until(ready.exists)
        go.write_text("go")
        assert await wait_until(
            lambda: sum(len(rows) for rows in seen.values()) == 16, timeout=10
        ), seen
        assert seen == LOAD_EXPECTED
    stdout, stderr = await asyncio.wait_for(child.communicate(), 30)
    assert child.returncode == 0, stderr.decode()


@pytest.mark.asyncio
async def test_partial_multi_event_sequence_keeps_the_written_event(tmp_path):
    path = tmp_path / "partial-events.db"
    async with AsyncBeaverDB(path) as db:
        blob = db.blob("b")
        _ = blob.events
        # blob.set composes put then set; fail only the second event.
        inject_event_failure(path, "blob:b", "set")
        await blob.set("k", b"one")
        assert await blob.get("k") == b"one"
    rows = pubsub(path)
    assert [event["event"] for _, event in rows] == ["put"]
    assert rows[0][1]["payload"] == {"key": "k"}


@pytest.mark.asyncio
async def test_explicit_emit_failure_reaches_the_caller(tmp_path):
    path = tmp_path / "explicit-failure.db"
    async with AsyncBeaverDB(path) as db:
        bus = db.events("manual")
        inject_event_failure(path, "manual", "tick")
        with pytest.raises(RuntimeError, match="injected event failure"):
            await bus.emit("tick", {"n": 1})
    assert pubsub(path) == []


@pytest.mark.asyncio
async def test_database_wide_event_failure_is_not_reported_as_success(tmp_path):
    path = tmp_path / "event-rollback.db"
    async with AsyncBeaverDB(path) as db:
        manager = db.dict("d")
        _ = manager.events
        # RAISE(ROLLBACK) discards the mutation as well. The best-effort path
        # must not turn that into a successful set.
        inject_event_failure(path, "dict:d", "set", "ROLLBACK")
        with pytest.raises(RuntimeError):
            await manager.set("a", 1)
        with pytest.raises(KeyError):
            await manager.get("a")
    assert pubsub(path) == []


@pytest.mark.asyncio
async def test_event_failure_inside_an_explicit_transaction(tmp_path):
    path = tmp_path / "event-explicit.db"
    async with AsyncBeaverDB(path) as db:
        manager = db.dict("d")
        _ = manager.events
        inject_event_failure(path, "dict:d", "set")

        async with db.transaction():
            await manager.set("a", 1)
        assert await manager.get("a") == 1
        assert pubsub(path) == []

        with pytest.raises(RuntimeError):
            async with db.transaction():
                await manager.set("b", 2)
                raise RuntimeError("rollback")
        assert pubsub(path) == []
        with pytest.raises(KeyError):
            await manager.get("b")
