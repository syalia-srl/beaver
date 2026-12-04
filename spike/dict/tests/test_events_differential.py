"""Differential scenarios at the installed 2.5 and 3.0 event boundaries.

Run with both distributions importable::

    pytest tests/test_events_differential.py

``beaver25`` (the installed 2.5.0 release) and ``beaver`` (the candidate)
are imported side by side and every
deterministic scenario runs twice on its own file. The two recorded deviations
-- failure isolation and uncommitted delivery -- are asserted explicitly:
2.5 kills the bus and leaks an uncommitted event, 3.0 survives and delivers
after commit.
"""

import asyncio
import json
import sqlite3
import time

import reference25

import pytest
from pydantic import BaseModel

PACKAGES = ["beaver25", "beaver"]


class User(BaseModel):
    name: str
    role: str = "user"


def factory(module_name):
    return __import__(module_name).AsyncBeaverDB


def event_class(module_name):
    return __import__(module_name).Event


async def wait_until(predicate, timeout=3.0, interval=0.005):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return True
        await asyncio.sleep(interval)
    return predicate()


async def wait_registered(module_name, db, bus):
    channel = f"__events_{bus._name}__"
    if module_name == "beaver25":
        engine = await db.pubsub_engine()
        return await wait_until(lambda: bool(engine._listeners.get(channel)))
    return await wait_until(lambda: bus._listener_count >= 1)


def rows(path):
    with sqlite3.connect(path) as connection:
        return list(
            connection.execute(
                "SELECT channel_name, message_payload FROM __beaver_pubsub_log__"
                " ORDER BY timestamp"
            )
        )


def bus_task(module_name, bus):
    if module_name == "beaver25":
        return bus._listener_task
    return bus._task


async def storage(module_name, path):
    db = await factory(module_name)(str(path)).connect()
    try:
        bus = db.events("desk")
        for value in ({"n": 1}, "two", 3):
            await bus.emit("custom", value)
        await db.dict("notes").events.emit("custom", {"n": 4})
    finally:
        await db.close()
    stored = rows(path)
    envelopes = [json.loads(payload) for _, payload in stored]
    return {
        "channels": [channel for channel, _ in stored],
        "keys": sorted(envelopes[0]),
        "events": [envelope["event"] for envelope in envelopes],
        "payloads": [envelope["payload"] for envelope in envelopes],
    }


async def identity(module_name, path):
    db = await factory(module_name)(str(path)).connect()
    try:
        bus = db.events("identity")
        seen = []

        def callback(event):
            seen.append(event.payload)

        first = await bus.attach("go", callback)
        second = await bus.attach("go", callback)
        registered = len(bus._callbacks["go"])
        await bus.emit("go", 1)
        await wait_until(lambda: seen)
        await first.off()
        await first.off()
        await bus.emit("go", 2)
        await asyncio.sleep(0.1)
        after_one = list(seen)
        await second.off()
        await bus.emit("go", 3)
        await asyncio.sleep(0.1)
        return {
            "registered": registered,
            "after_one": after_one,
            "after_both": seen,
            "empty": bus._callbacks["go"],
            "singleton": db.events("identity") is bus,
        }
    finally:
        await db.close()


async def multiple(module_name, path):
    db = await factory(module_name)(str(path)).connect()
    try:
        bus = db.events("multiple")
        order = []

        def one(event):
            order.append("one")

        def two(event):
            order.append("two")

        def three(event):
            order.append("three")

        for callback in (one, two, three):
            await bus.attach("go", callback)
        await bus.emit("go", None)
        await wait_until(lambda: len(order) == 3)
        return order
    finally:
        await db.close()


async def typed(module_name, path):
    db = await factory(module_name)(str(path)).connect()
    try:
        bus = db.events("typed", model=User)
        seen = []

        def callback(event):
            seen.append((type(event.payload).__name__, event.payload.name))

        await bus.attach("signup", callback)
        await bus.emit("signup", {"name": "Ana"})
        await bus.emit("signup", User(name="Bea"))
        await wait_until(lambda: len(seen) == 2)
        event = event_class(module_name)
        return {"seen": seen, "fields": sorted(event.model_json_schema()["properties"])}
    finally:
        await db.close()


async def no_replay(module_name, path):
    db = await factory(module_name)(str(path)).connect()
    try:
        bus = db.events("replay")
        await bus.emit("go", "before")
        seen = []
        await bus.attach("go", lambda event: seen.append(event.payload))
        await asyncio.sleep(0.25)
        before = list(seen)
        await bus.emit("go", "after")
        await wait_until(lambda: seen)
        return {"before": before, "after": list(seen)}
    finally:
        await db.close()


async def manager_portal(module_name, path):
    db = await factory(module_name)(str(path)).connect()
    try:
        notes = db.dict("notes")
        seen = []
        await notes.on("set", lambda event: seen.append(event.payload))
        await notes.events.emit("set", {"key": "k"})
        await wait_until(lambda: seen)
        await notes.off("set", notes.events._callbacks["set"][0])
        return {
            "seen": seen,
            "topic": notes.events._name,
            "channel": rows(path)[-1][0],
        }
    finally:
        await db.close()


pytestmark = pytest.mark.skipif(
    reference25.load() is None,
    reason="the differential lane needs an interpreter with beaver-db==2.5.0",
)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "scenario",
    [storage, identity, multiple, typed, no_replay, manager_portal],
    ids=lambda function: function.__name__,
)
async def test_deterministic_scenarios_match(tmp_path, scenario):
    results = {}
    for module_name in PACKAGES:
        results[module_name] = await scenario(
            module_name, tmp_path / f"{module_name}-{scenario.__name__}.db"
        )
    assert results["beaver25"] == results["beaver"], results


@pytest.mark.asyncio
async def test_uncommitted_delivery_is_the_recorded_deviation(tmp_path):
    results = {}
    for module_name in PACKAGES:
        path = tmp_path / f"{module_name}-tx.db"
        db = await factory(module_name)(str(path)).connect()
        try:
            bus = db.events("tx")
            seen = []
            await bus.attach("go", lambda event: seen.append(event.payload))
            await wait_registered(module_name, db, bus)
            async with db.transaction():
                await bus.emit("go", "uncommitted")
                await asyncio.sleep(0.25)
                before = list(seen)
            after = await wait_until(lambda: seen) and list(seen)
            results[module_name] = {"before": before, "after": after}
        finally:
            await db.close()
    # 2.5's poller shares the writer's connection and leaks the row; 3.0 reads
    # through the connection lock and delivers only after commit.
    assert results["beaver25"]["before"] == ["uncommitted"]
    assert results["beaver"]["before"] == []
    assert results["beaver25"]["after"] == ["uncommitted"]
    assert results["beaver"]["after"] == ["uncommitted"]


@pytest.mark.asyncio
async def test_callback_failure_is_the_recorded_deviation(tmp_path):
    results = {}
    for module_name in PACKAGES:
        path = tmp_path / f"{module_name}-failure.db"
        db = await factory(module_name)(str(path)).connect()
        loop = asyncio.get_running_loop()
        reported = []
        previous = loop.get_exception_handler()
        loop.set_exception_handler(lambda l, context: reported.append(context))
        try:
            bus = db.events("failure")
            seen = []

            def bad(event):
                raise RuntimeError("sync boom")

            await bus.attach("go", bad)
            await bus.attach("go", lambda event: seen.append(event.payload))
            await bus.emit("go", 1)
            await asyncio.sleep(0.3)
            task = bus_task(module_name, bus)
            results[module_name] = {
                "seen": seen,
                "task_done": task.done() if task is not None else None,
            }
        finally:
            await db.close()
            loop.set_exception_handler(previous)
    # 2.5's sync exception ends the dispatch task and the second callback
    # never runs; 3.0 reports it and keeps the bus alive.
    assert results["beaver25"] == {"seen": [], "task_done": True}
    assert results["beaver"] == {"seen": [1], "task_done": False}
