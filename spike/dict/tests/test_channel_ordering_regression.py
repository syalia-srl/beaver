"""A third writer must not let the listener cursor skip a later commit.

The failure this guards: a publisher read its wall-clock timestamp before it
held the SQLite writer lock. A third connection could commit a later timestamp
while the publisher waited; the listener advanced its cursor to that row, then
the publisher committed an earlier timestamp that the cursor had already
passed. The message stayed in history and never reached the live subscription.

The transaction is deferred on purpose. Its publish therefore waits for the
external writer before it can reserve the writer lock, and it stays uncommitted
while the listener reads the external row. That makes the ordering
deterministic: the external row is visible first, the transaction row second,
and the subscription must deliver both once in commit order.
"""

from __future__ import annotations

import asyncio
import json
import sqlite3
import time

import pytest

from beaver_spike import AsyncBeaverDB


async def wait_registered(channel, timeout=5.0):
    deadline = asyncio.get_running_loop().time() + timeout
    while channel._listener_count < 1:
        if asyncio.get_running_loop().time() > deadline:
            raise AssertionError("the subscription never registered")
        await asyncio.sleep(0)


@pytest.mark.asyncio
async def test_third_writer_does_not_hide_a_transaction_row(tmp_path):
    path = tmp_path / "ordering.db"
    reader = AsyncBeaverDB(path)
    writer = AsyncBeaverDB(path)
    await reader.connect()
    await writer.connect()
    third = sqlite3.connect(path, timeout=10)
    generator = None
    commit = None
    transaction_task = None
    try:
        channel = reader.channel("c")
        generator = channel.listen()
        first_message = asyncio.create_task(anext(generator))
        await wait_registered(channel)

        third.execute("BEGIN IMMEDIATE")
        entered = asyncio.Event()
        published = asyncio.Event()
        commit = asyncio.Event()

        async def run_transaction():
            transaction = writer.transaction(write=False)
            await transaction.__aenter__()
            try:
                entered.set()
                await writer.channel("c").publish("transaction")
                published.set()
                await commit.wait()
            finally:
                await transaction.__aexit__(None, None, None)

        transaction_task = asyncio.create_task(run_transaction())
        await asyncio.wait_for(entered.wait(), 5)
        await asyncio.sleep(0.2)

        third_stamp = time.time()
        third.execute(
            "INSERT INTO __beaver_pubsub_log__ "
            "(timestamp, channel_name, message_payload) VALUES (?, 'c', ?)",
            (third_stamp, json.dumps("third")),
        )
        third.commit()

        # The transaction publish returns with its row still uncommitted.
        await asyncio.wait_for(published.wait(), 5)
        first = await asyncio.wait_for(first_message, 5)
        assert first.payload == "third"

        commit.set()
        await asyncio.wait_for(transaction_task, 5)
        second = await asyncio.wait_for(anext(generator), 5)
        assert second.payload == "transaction"
        assert first.timestamp < second.timestamp
        assert third_stamp < second.timestamp

        history = await reader.channel("c").history()
        assert [message.payload for message in history] == ["third", "transaction"]
        assert history[0].timestamp < history[1].timestamp
    finally:
        if generator is not None:
            await generator.aclose()
        if transaction_task is not None:
            if not transaction_task.done():
                commit.set()
            await asyncio.gather(transaction_task, return_exceptions=True)
        await writer.close()
        await reader.close()
        third.close()
