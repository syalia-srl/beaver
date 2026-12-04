"""Differential scenarios at the installed 2.5 and 3.0 public boundaries.

Run with both distributions importable::

    pip install beaver-db==2.5.0 beaver_db-*.whl
    pytest tests/test_channel_differential.py

The two packages are imported side by side (``beaver25`` and ``beaver``)
and every scenario runs twice on its own file. Timestamps are compared only for
strict order, never for value. Registration and cleanup are waited for through
each package's own bookkeeping, so a slow poll cannot turn an assertion into a
timing race.

Limits: the late-registration case covers one boundary only, a row the 2.5
poller has already passed (proved with a sentinel on another channel). It does
not assert a general replay rule for a row published while the poller was
between ticks, and it does not compare the exact instant the two hubs register.
Those boundaries are deliberately not part of the 3.0 contract.
"""

import asyncio
import tempfile
from pathlib import Path

import reference25

import pytest
from pydantic import BaseModel

PACKAGES = ["beaver25", "beaver"]


class Message(BaseModel):
    text: str
    count: int


def factory(module_name):
    module = __import__(module_name)
    return module.AsyncBeaverDB


async def wait_registered(db, channel, module_name, count=1):
    """Block until `count` subscriptions on `channel` exist."""
    if module_name == "beaver25":
        engine = await db.pubsub_engine()
        deadline = asyncio.get_running_loop().time() + 10
        while len(engine._listeners.get(channel._name, [])) < count:
            if asyncio.get_running_loop().time() > deadline:
                raise AssertionError("subscription did not register")
            await asyncio.sleep(0.005)
    else:
        deadline = asyncio.get_running_loop().time() + 10
        while channel._listener_count < count:
            if asyncio.get_running_loop().time() > deadline:
                raise AssertionError("subscription did not register")
            await asyncio.sleep(0)


async def wait_unregistered(db, channel, module_name):
    if module_name == "beaver25":
        engine = await db.pubsub_engine()
        deadline = asyncio.get_running_loop().time() + 10
        while engine._listeners.get(channel._name):
            if asyncio.get_running_loop().time() > deadline:
                raise AssertionError("subscription did not unregister")
            await asyncio.sleep(0.005)
    else:
        deadline = asyncio.get_running_loop().time() + 10
        while channel._listener_count:
            if asyncio.get_running_loop().time() > deadline:
                raise AssertionError("subscription did not unregister")
            await asyncio.sleep(0)


async def storage(db, module_name):
    channel = db.channel("news")
    assert await channel.publish({"a": 1}) is None
    await channel.publish("two")
    await channel.publish(3)
    other = db.channel("other")
    await other.publish("kept")
    history = await channel.history()
    newest = await channel.history(1)
    empty = await channel.history(0)
    everything = await channel.history(-1)
    result = {
        "count": await channel.count(),
        "other": await other.count(),
        "payloads": [message.payload for message in history],
        "channels": [message.channel for message in history],
        "ordered": all(
            left.timestamp < right.timestamp
            for left, right in zip(history, history[1:])
        ),
        "newest": [message.payload for message in newest],
        "empty": empty,
        "everything": [message.payload for message in everything],
    }
    await channel.clear()
    result["after_clear"] = await channel.count()
    result["other_after_clear"] = await other.count()
    return result


async def typed(db, module_name):
    channel = db.channel("typed", model=Message)
    await channel.publish(Message(text="hello", count=1))
    await channel.publish({"text": "world", "count": 2})
    return [
        (
            message.payload.__class__.__name__,
            message.payload.text,
            message.payload.count,
        )
        for message in await channel.history()
    ]


async def fanout(db, module_name):
    channel = db.channel("fan")

    async def consume(count):
        generator = channel.listen()
        return [(await anext(generator)).payload for _ in range(count)]

    first = asyncio.create_task(consume(3))
    second = asyncio.create_task(consume(3))
    await wait_registered(db, channel, module_name, 2)
    for value in (1, 2, 3):
        await channel.publish(value)
    return [await asyncio.wait_for(first, 10), await asyncio.wait_for(second, 10)]


async def late_subscription(db, module_name):
    channel = db.channel("c")
    sync = db.channel("sync")
    sync_generator = sync.listen()
    sync_task = asyncio.create_task(anext(sync_generator))
    await wait_registered(db, sync, module_name)

    # The sync message is published after "before"; a consumer that sees the
    # sync message proves the dispatcher has already passed "before".
    await channel.publish("before")
    await sync.publish("sentinel")
    assert (await asyncio.wait_for(sync_task, 10)).payload == "sentinel"
    await sync_generator.aclose()

    late_generator = channel.listen()
    late_task = asyncio.create_task(anext(late_generator))
    await wait_registered(db, channel, module_name)
    await channel.publish("after")
    late = (await asyncio.wait_for(late_task, 10)).payload
    await late_generator.aclose()
    return {"late": late, "history": [m.payload for m in await channel.history()]}


async def cancellation(db, module_name):
    channel = db.channel("cancel")
    generator = channel.listen()
    task = asyncio.create_task(anext(generator))
    await wait_registered(db, channel, module_name)
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    await wait_unregistered(db, channel, module_name)

    fresh = channel.listen()
    fresh_task = asyncio.create_task(anext(fresh))
    await wait_registered(db, channel, module_name)
    await channel.publish("still-works")
    payload = (await asyncio.wait_for(fresh_task, 10)).payload
    await fresh.aclose()
    return {
        "payload": payload,
        "listeners": (
            channel._listener_count
            if module_name != "beaver"
            else len((await db.pubsub_engine())._listeners.get("cancel", []))
        ),
    }


async def transactions(db, module_name):
    channel = db.channel("tx")
    await channel.publish("outside")
    async with db.transaction():
        await channel.publish("committed")
        inside = await channel.count()
    after = [message.payload for message in await channel.history()]
    with pytest.raises(RuntimeError):
        async with db.transaction():
            await channel.publish("rolled")
            raise RuntimeError("boom")
    rolled = [message.payload for message in await channel.history()]
    return {"inside": inside, "after": after, "rolled": rolled}


async def two_handles(path, module_name):
    module = __import__(module_name)
    writer = module.AsyncBeaverDB(str(path))
    reader = module.AsyncBeaverDB(str(path))
    await writer.connect()
    await reader.connect()
    try:
        channel = reader.channel("cross")
        generator = channel.listen()
        task = asyncio.create_task(anext(generator))
        await wait_registered(reader, channel, module_name)
        await writer.channel("cross").publish("cross-handle")
        payload = (await asyncio.wait_for(task, 10)).payload
        await generator.aclose()
        return {"payload": payload, "history": len(await channel.history())}
    finally:
        await writer.close()
        await reader.close()


async def run(module_name):
    root = Path(tempfile.mkdtemp(prefix=f"channel-diff-{module_name}-"))
    database = factory(module_name)
    result = {}

    async with database(root / "basic.db") as db:
        result["storage"] = await storage(db, module_name)
    async with database(root / "typed.db") as db:
        result["typed"] = await typed(db, module_name)
    async with database(root / "fan.db") as db:
        result["fanout"] = await fanout(db, module_name)
    async with database(root / "late.db") as db:
        result["late"] = await late_subscription(db, module_name)
    async with database(root / "cancel.db") as db:
        result["cancel"] = await cancellation(db, module_name)
    async with database(root / "tx.db") as db:
        result["tx"] = await transactions(db, module_name)
    result["handles"] = await two_handles(root / "two.db", module_name)
    return result


@pytest.mark.asyncio
async def test_installed_25_and_30_agree():
    if reference25.load() is None:
        pytest.skip("the differential lane needs an interpreter with beaver-db==2.5.0")
    results = {}
    for name in PACKAGES:
        results[name] = await run(name)
    assert results["beaver25"] == results["beaver"]
