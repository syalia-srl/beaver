"""Channels through the installed wheel."""

import asyncio
import sqlite3

import pytest
from pydantic import BaseModel, ValidationError

from beaver_spike import (
    AsyncBeaverChannel,
    AsyncBeaverDB,
    ChannelMessage,
    SessionClosedError,
)


async def wait_registered(channel, count=1, timeout=5.0):
    """Wait until the same manager reports `count` live subscriptions."""
    deadline = asyncio.get_running_loop().time() + timeout
    while channel._listener_count < count:
        if asyncio.get_running_loop().time() > deadline:
            raise AssertionError("the subscription never registered")
        await asyncio.sleep(0)


async def listen_once(channel, timeout=5.0):
    """Start one consumer and wait until its subscription is registered."""
    generator = channel.listen()
    task = asyncio.create_task(anext(generator))
    try:
        await wait_registered(channel, timeout=timeout)
    except AssertionError:
        task.cancel()
        raise
    return generator, task


def test_factory_shape_and_validation(tmp_path):
    db = AsyncBeaverDB(tmp_path / "shape.db")
    with pytest.raises(TypeError, match="non-empty"):
        db.channel("")
    with pytest.raises(TypeError, match="non-empty"):
        db.channel(1)
    channel = db.channel("shape")
    assert isinstance(channel, AsyncBeaverChannel)
    assert channel.name == "shape"
    assert channel._listener_count == 0


@pytest.mark.asyncio
async def test_publish_history_count_and_clear(tmp_path):
    async with AsyncBeaverDB(tmp_path / "basic.db") as db:
        channel = db.channel("news")
        assert await channel.publish({"a": 1}) is None
        await channel.publish("two")
        assert await channel.count() == 2

        history = await channel.history()
        assert [message.payload for message in history] == [{"a": 1}, "two"]
        assert all(isinstance(message, ChannelMessage) for message in history)
        assert [message.channel for message in history] == ["news", "news"]
        assert history[0].timestamp < history[1].timestamp

        # The newest limit comes back oldest first; 0 is empty and a negative
        # limit is all rows, matching the released SQLite behaviour.
        assert [message.payload for message in await channel.history(1)] == ["two"]
        assert await channel.history(0) == []
        assert len(await channel.history(-1)) == 2

        other = db.channel("other")
        await other.publish("kept")
        await channel.clear()
        assert await channel.count() == 0
        assert await other.count() == 1


@pytest.mark.asyncio
async def test_typed_model_round_trip(tmp_path):
    class Message(BaseModel):
        text: str
        count: int

    async with AsyncBeaverDB(tmp_path / "typed.db") as db:
        channel = db.channel("typed", model=Message)
        await channel.publish(Message(text="hello", count=1))
        await channel.publish({"text": "world", "count": 2})
        history = await channel.history()
        assert [message.payload.text for message in history] == ["hello", "world"]
        assert all(isinstance(message.payload, Message) for message in history)

        # The released publish did not validate against the model; the failure
        # surfaced when the message was read.
        await channel.publish({"wrong": True})
        with pytest.raises(ValidationError):
            await channel.history()


@pytest.mark.asyncio
async def test_multi_subscriber_fanout_and_order(tmp_path):
    async with AsyncBeaverDB(tmp_path / "fanout.db") as db:
        channel = db.channel("broadcast")
        first = channel.listen()
        second = channel.listen()
        first_task = asyncio.create_task(anext(first))
        second_task = asyncio.create_task(anext(second))
        await wait_registered(channel, 2)
        assert channel._listener_count == 2

        for value in (1, 2, 3):
            await channel.publish(value)
        # Both consumers share the published stream; each task reads the first
        # message, then the generators are drained in order.
        assert (await asyncio.wait_for(first_task, 5)).payload == 1
        assert (await asyncio.wait_for(second_task, 5)).payload == 1
        assert (await asyncio.wait_for(anext(first), 5)).payload == 2
        assert (await asyncio.wait_for(anext(second), 5)).payload == 2
        assert (await asyncio.wait_for(anext(first), 5)).payload == 3
        assert (await asyncio.wait_for(anext(second), 5)).payload == 3
        await first.aclose()
        await second.aclose()


@pytest.mark.asyncio
async def test_empty_and_late_subscriptions_do_not_replay(tmp_path):
    async with AsyncBeaverDB(tmp_path / "late.db") as db:
        channel = db.channel("c")
        await channel.publish("before-1")
        await channel.publish("before-2")

        generator, task = await listen_once(channel)
        await channel.publish("after")
        assert (await asyncio.wait_for(task, 5)).payload == "after"
        assert await channel.count() == 3
        await generator.aclose()

        # A subscription created after a row was read does not see it.
        second = channel.listen()
        second_task = asyncio.create_task(anext(second))
        await wait_registered(channel)
        await channel.publish("only-new")
        assert (await asyncio.wait_for(second_task, 5)).payload == "only-new"
        await second.aclose()


@pytest.mark.asyncio
async def test_idle_backlog_between_two_registrations_is_not_replayed(tmp_path):
    async with AsyncBeaverDB(tmp_path / "between.db") as db:
        channel = db.channel("c")
        first = channel.listen()
        first_task = asyncio.create_task(anext(first))
        await wait_registered(channel, 1)
        await channel.publish("between-1")
        await channel.publish("between-2")

        # Let the registration clock move past both rows. There is no duration
        # assertion; the point is only that the second mark is later.
        await asyncio.sleep(0.01)
        second = channel.listen()
        second_task = asyncio.create_task(anext(second))
        await wait_registered(channel, 2)
        await channel.publish("after")

        # The first subscriber drains the backlog it registered before; the
        # second sees only the row published after its own registration.
        assert (await asyncio.wait_for(first_task, 5)).payload == "between-1"
        assert (await asyncio.wait_for(second_task, 5)).payload == "after"
        assert (await asyncio.wait_for(anext(first), 5)).payload == "between-2"
        assert (await asyncio.wait_for(anext(first), 5)).payload == "after"
        await first.aclose()
        await second.aclose()


@pytest.mark.asyncio
async def test_cancelling_a_consumer_unregisters_it(tmp_path):
    async with AsyncBeaverDB(tmp_path / "cancel.db") as db:
        channel = db.channel("c")
        generator, task = await listen_once(channel)
        await channel.publish("first")
        assert (await asyncio.wait_for(task, 5)).payload == "first"
        assert channel._listener_count == 1

        pending = asyncio.create_task(anext(generator))
        await wait_registered(channel)
        pending.cancel()
        with pytest.raises(asyncio.CancelledError):
            await pending
        assert channel._listener_count == 0

        # The channel keeps working and a fresh subscriber only sees new rows.
        fresh = channel.listen()
        fresh_task = asyncio.create_task(anext(fresh))
        await wait_registered(channel)
        await channel.publish("second")
        assert (await asyncio.wait_for(fresh_task, 5)).payload == "second"
        await fresh.aclose()


@pytest.mark.asyncio
async def test_breaking_the_loop_unregisters(tmp_path):
    async with AsyncBeaverDB(tmp_path / "break.db") as db:
        channel = db.channel("c")
        generator = channel.listen()
        task = asyncio.create_task(anext(generator))
        await wait_registered(channel)
        await channel.publish("one")
        await asyncio.wait_for(task, 5)
        await generator.aclose()
        assert channel._listener_count == 0


@pytest.mark.asyncio
async def test_transaction_commit_and_rollback(tmp_path):
    async with AsyncBeaverDB(tmp_path / "tx.db") as db:
        channel = db.channel("c")
        await channel.publish("outside")

        async with db.transaction():
            await channel.publish("committed")
            assert await channel.count() == 2
        assert await channel.count() == 2

        with pytest.raises(RuntimeError):
            async with db.transaction():
                await channel.publish("rolled")
                raise RuntimeError("boom")
        assert [message.payload for message in await channel.history()] == [
            "outside",
            "committed",
        ]


@pytest.mark.asyncio
async def test_listening_inside_a_transaction_is_refused(tmp_path):
    async with AsyncBeaverDB(tmp_path / "listen-tx.db") as db:
        channel = db.channel("c")
        with pytest.raises(RuntimeError, match="open transaction"):
            async with db.transaction():
                await anext(channel.listen())


@pytest.mark.asyncio
async def test_two_handles_on_one_file_deliver(tmp_path):
    path = tmp_path / "shared.db"
    async with AsyncBeaverDB(path) as writer, AsyncBeaverDB(path) as reader:
        channel = reader.channel("c")
        subscription = channel.listen()
        task = asyncio.create_task(anext(subscription))
        await wait_registered(channel)
        assert channel._listener_count == 1
        await writer.channel("c").publish("cross-handle")
        assert (await asyncio.wait_for(task, 5)).payload == "cross-handle"
        await subscription.aclose()


@pytest.mark.asyncio
async def test_closed_database_is_reported(tmp_path):
    db = AsyncBeaverDB(tmp_path / "closed.db")
    await db.connect()
    channel = db.channel("c")
    await db.close()
    with pytest.raises(SessionClosedError):
        await channel.publish("no")


@pytest.mark.asyncio
async def test_database_close_wakes_a_blocked_subscription(tmp_path):
    db = AsyncBeaverDB(tmp_path / "close-wake.db")
    await db.connect()
    channel = db.channel("c")
    generator, task = await listen_once(channel)
    await db.close()
    with pytest.raises(SessionClosedError):
        await asyncio.wait_for(task, 2)
    assert channel._listener_count == 0
    await generator.aclose()


@pytest.mark.asyncio
async def test_database_close_does_not_deliver_a_buffered_message(tmp_path):
    db = AsyncBeaverDB(tmp_path / "close-buffer.db")
    await db.connect()
    channel = db.channel("c")
    generator = channel.listen()
    task = asyncio.create_task(anext(generator))
    await wait_registered(channel)
    assert channel._listener_count == 1

    await channel.publish("first")
    assert (await asyncio.wait_for(task, 5)).payload == "first"
    await channel.publish("buffered")
    await db.close()
    with pytest.raises(SessionClosedError):
        await anext(generator)
    assert channel._listener_count == 0


@pytest.mark.asyncio
async def test_subscription_retries_connection_contention(tmp_path):
    db = AsyncBeaverDB(tmp_path / "contention.db", connection_timeout=0.05)
    await db.connect()
    channel = db.channel("c")
    generator, task = await listen_once(channel)

    async def hold():
        async with db.transaction():
            await asyncio.sleep(0.25)

    holder = asyncio.create_task(hold())
    await asyncio.sleep(0.2)
    assert not task.done(), "the subscription ended on a recoverable lock wait"
    await asyncio.wait_for(holder, 5)

    await channel.publish("after-contention")
    assert (await asyncio.wait_for(task, 5)).payload == "after-contention"
    await generator.aclose()


@pytest.mark.asyncio
async def test_permanent_read_failure_reaches_the_consumer(tmp_path):
    path = tmp_path / "permanent.db"
    db = AsyncBeaverDB(path)
    await db.connect()
    channel = db.channel("c")
    generator, task = await listen_once(channel)

    raw = sqlite3.connect(path, timeout=10)
    raw.execute("DROP TABLE __beaver_pubsub_log__")
    raw.commit()
    raw.close()

    with pytest.raises(Exception, match="no such table"):
        await asyncio.wait_for(task, 2)
    assert channel._listener_count == 0
    await generator.aclose()
