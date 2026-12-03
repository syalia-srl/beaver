"""Channels backed by the native Beaver engine.

A channel is an append-only log in the released ``__beaver_pubsub_log__``
table. ``publish`` appends a message, ``history`` reads the newest N and
``count``/``clear`` work on one channel's rows. ``listen`` is a live,
local-only subscription: messages published after it starts are delivered in
timestamp order, messages published before it are not replayed while the wall
clock is well behaved, every subscriber gets its own copy, and dropping or
cancelling the iterator unregisters it. The registration boundary is a
wall-clock timestamp, so a backward step can make the rule fail in either
direction: a row committed after registration but stamped behind that instant
is missed, and a row committed before registration but stamped ahead of it is
replayed. External writers are judged by their timestamps too. Within one
clock domain the post-registration boundary is deterministic; the writer lock
does not remove clock skew. Two database handles or two processes on one file
each own a hub, and a listener reads the other's rows once they commit.

The queue is unbounded, as the 2.5 ``asyncio.Queue`` was: a slow consumer grows
memory and never blocks a publisher. A channel cannot be awaited from inside an
open transaction on the same database; publish, history, count and clear do
join the transaction and are discarded on rollback.
"""

from __future__ import annotations

import asyncio
import json
from typing import TYPE_CHECKING, Any, AsyncIterator

from pydantic import BaseModel

from ._native import SessionClosedError

if TYPE_CHECKING:
    from . import AsyncBeaverDB
from .events import _EventsMixin
from .lifecycle import _locked_mutation


class ChannelMessage[T](BaseModel):
    """One published message."""

    channel: str
    payload: T
    timestamp: float


class PubSubEngine:
    """The 2.5 queue interface over the native channel hub."""

    def __init__(self, db: "AsyncBeaverDB"):
        self.db = db
        self._generation = db._generation
        self._running = False
        self._listeners = {}

    def _check_open(self) -> None:
        if self._generation != self.db._generation:
            raise SessionClosedError("pubsub engine belongs to a closed database")

    async def start(self) -> None:
        self._check_open()
        self.db._connected()
        if self._running:
            return

        try:
            for key in self._listeners:
                self._attach(key)
        except Exception:
            await self.stop()
            raise
        self._running = True

    async def stop(self) -> None:
        self._running = False
        tasks = []
        for key, listener in self._listeners.items():
            if listener is not None:
                self._listeners[key] = None
                tasks.append(self._detach(listener))
        await asyncio.gather(*tasks, return_exceptions=True)

    async def _close(self) -> None:
        self._running = False
        listeners = self._listeners
        self._listeners = {}
        tasks = [self._detach(listener) for listener in listeners.values() if listener]
        await asyncio.gather(*tasks, return_exceptions=True)

    def subscribe(self, channel: str) -> asyncio.Queue[ChannelMessage[str]]:
        self._check_open()
        self.db._connected()
        if self.db._scopes.get(asyncio.current_task()) is not None:
            raise RuntimeError(
                "cannot listen for channel messages inside an open transaction"
            )
        if not isinstance(channel, str) or not channel:
            raise TypeError("Channel name must be a non-empty string.")
        queue = asyncio.Queue()
        key = (channel, queue)
        if self._running:
            self._attach(key)
        else:
            self._listeners[key] = None
        return queue

    def _attach(self, key) -> None:
        channel, queue = key
        native = self.db._connected().subscribe(channel)
        task = asyncio.create_task(self._deliver(native, queue))
        self._listeners[key] = (native, task)
        task.add_done_callback(lambda finished: self._finished(key, finished))

    def unsubscribe(self, channel: str, queue: asyncio.Queue) -> None:
        listener = self._listeners.pop((channel, queue), None)
        if listener is not None:
            self._detach(listener)

    @staticmethod
    def _detach(listener):
        native, task = listener
        native.close()
        task.cancel()
        return task

    def _finished(self, key, task):
        listener = self._listeners.get(key)
        if listener is not None and listener[1] is task:
            self._listeners.pop(key)
            listener[0].close()
        if not task.cancelled():
            task.result()

    async def _deliver(self, subscription, queue):
        while self._running and self._generation == self.db._generation:
            timestamp, channel, raw = await subscription.next()
            if self._generation != self.db._generation:
                return
            queue.put_nowait(
                ChannelMessage(channel=channel, payload=raw, timestamp=timestamp)
            )


class AsyncBeaverChannel[T: BaseModel](_EventsMixin):
    """One named channel on a database or transaction."""

    def __init__(
        self,
        name: str,
        db: "AsyncBeaverDB",
        model: type[T] | None = None,
    ):
        if not isinstance(name, str) or not name:
            raise TypeError("Channel name must be a non-empty string.")
        self._name = name
        self._db = db
        self._model = model
        self._listeners = 0
        self._init_lifecycle()

    @property
    def name(self) -> str:
        return self._name

    @property
    def _listener_count(self) -> int:
        """Live subscriptions created through this handle, for the tests."""
        return self._listeners

    def _handle(self):
        native = self._db._connected()
        scope = self._db._scopes.get(asyncio.current_task())
        return (native if scope is None else scope.tx).channel(self._name)

    def _serialize(self, value: Any) -> str:
        if isinstance(value, BaseModel):
            return value.model_dump_json()
        return json.dumps(value, allow_nan=False)

    def _deserialize(self, raw: str) -> T:
        if self._model is not None:
            return self._model.model_validate_json(raw)
        return json.loads(raw)

    def _message(self, channel: str, raw: str, timestamp: float) -> ChannelMessage[T]:
        return ChannelMessage(
            channel=channel, payload=self._deserialize(raw), timestamp=timestamp
        )

    def _refuse_inside_transaction(self) -> None:
        if self._db._scopes.get(asyncio.current_task()) is not None:
            raise RuntimeError(
                "cannot listen for channel messages inside an open transaction"
            )

    @_locked_mutation
    async def publish(self, payload: T) -> None:
        """Append one message. The stored timestamp is assigned by the engine."""
        await self._handle().publish(self._serialize(payload))

    async def history(self, limit: int = 100) -> list[ChannelMessage[T]]:
        """The newest ``limit`` messages, oldest first. A negative limit is all."""
        rows = await self._handle().history(limit)
        return [self._message(channel, raw, stamp) for stamp, channel, raw in rows]

    async def count(self) -> int:
        """The number of stored messages for this channel."""
        return await self._handle().count()

    @_locked_mutation
    async def clear(self) -> None:
        """Delete this channel's messages; other channels are untouched."""
        await self._handle().clear()

    async def listen(self) -> AsyncIterator[ChannelMessage[T]]:
        """Yield messages published after this subscription starts.

        The registration boundary is a wall-clock timestamp. A row committed
        after registration but stamped behind that instant is missed; a row
        committed before registration but stamped ahead of it is replayed.
        External writers are judged by their timestamps too. Within one clock
        domain the post-registration boundary is deterministic; a backward
        clock step breaks it in either direction.

        Cancelling the consumer, breaking the loop or closing the generator
        unregisters the subscription. Closing the database also closes every
        live subscription: a waiter already blocked in ``next`` is woken and
        raises ``SessionClosedError``, and a later iteration does the same
        instead of delivering a message buffered before the close.
        """
        self._refuse_inside_transaction()
        generation = self._db._generation
        subscription = await self._handle().listen()
        self._listeners += 1
        try:
            self._check_generation(generation)
            self._db._register_channel_subscription(subscription)
            while True:
                self._check_generation(generation)
                self._refuse_inside_transaction()
                try:
                    timestamp, channel, raw = await subscription.next()
                except ValueError:
                    if self._db._generation != generation:
                        raise SessionClosedError(
                            "database closed during channel subscription"
                        ) from None
                    raise
                self._check_generation(generation)
                yield self._message(channel, raw, timestamp)
        finally:
            self._db._unregister_channel_subscription(subscription)
            self._listeners -= 1
            subscription.close()

    def _check_generation(self, generation: int) -> None:
        if self._db._generation != generation:
            raise SessionClosedError("database closed during channel subscription")
