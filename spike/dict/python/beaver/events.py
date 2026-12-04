"""Events on top of the native channel engine.

One bus is one channel named ``__events_<topic>__``. ``emit`` appends a typed
envelope (``id``, ``event``, ``payload``, ``timestamp``) and a dispatch task per
bus reads the channel and calls the registered callbacks. The envelope, the
channel name and the callback rules are 2.5's; the storage is the released
``__beaver_pubsub_log__`` table, so a 2.5 process and a 3.0 process exchange
events on one file.

Delivery is live and local-only: an event published before ``attach`` is
history and is not replayed, and the registration boundary is a wall-clock
instant (the clock-rollback limits recorded for the channel apply). An attach
that must start the listener inside an open transaction is refused loudly; an
``emit`` inside one joins the transaction, so a rollback delivers nothing.

A callback that raises is reported through the event loop's exception handler
and does not stop the bus; a malformed envelope or a payload that fails the
typed model is reported and skipped. 2.5 killed the whole dispatch task on the
first such failure, which is a deliberate deviation.
"""

from __future__ import annotations

import asyncio
import inspect
import time
import uuid
import weakref
from typing import TYPE_CHECKING, Any, Callable

from pydantic import BaseModel, Field

from ._native import SessionClosedError
from .lifecycle import _LifecycleMixin, _locked_mutation

if TYPE_CHECKING:
    from . import AsyncBeaverDB


class Event[T](BaseModel):
    """One event envelope, as 2.5 wrote it into the channel row."""

    id: str = Field(default_factory=lambda: uuid.uuid4().hex)
    event: str
    payload: T
    timestamp: float = Field(default_factory=time.time)


class EventHandler:
    """The handle ``attach`` returns; ``off`` removes that one callback.

    It holds a weak reference to the bus, so a handler whose bus was dropped
    cannot resurrect it: ``off`` is then a no-op, as in 2.5. Closing is
    idempotent.
    """

    def __init__(
        self,
        manager: "AsyncBeaverEvents",
        event: str,
        callback: Callable[[Event[Any]], Any],
    ):
        self._manager_ref = weakref.ref(manager)
        self._event = event
        self._callback = callback
        self._closed = False

    async def off(self) -> None:
        """Remove the callback. Safe to call more than once."""
        if self._closed:
            return
        manager = self._manager_ref()
        if manager is not None:
            await manager.detach(self._event, self._callback)
        self._closed = True


class AsyncBeaverEvents[T: BaseModel](_LifecycleMixin):
    """One event bus for a standalone name or a manager's ``<kind>:<name>``."""

    def __init__(
        self,
        name: str,
        db: "AsyncBeaverDB",
        model: type[T] | None = None,
    ):
        if not isinstance(name, str) or not name:
            raise TypeError("Event name must be a non-empty string.")
        self._name = name
        self._topic = name
        self._db = db
        self._model = model
        self._callbacks: dict[str, list[Callable[[Event[T]], Any]]] = {}
        self._task: asyncio.Task | None = None
        self._stream = None
        self._bus_lock = asyncio.Lock()
        self._closed = False
        self._generation = db._generation
        self._init_lifecycle()

    @property
    def name(self) -> str:
        return self._name

    @property
    def topic(self) -> str:
        return self._topic

    @property
    def _listener_count(self) -> int:
        """Live dispatch tasks, for the tests."""
        return 1 if self._task is not None and not self._task.done() else 0

    def _handle(self):
        db = self._db
        native = db._connected()
        scope = db._scopes.get(asyncio.current_task())
        return (native if scope is None else scope.tx).events(self._topic)

    def _event_model(self):
        return Event[self._model] if self._model is not None else Event

    async def _ensure_listener(self) -> None:
        async with self._bus_lock:
            if self._closed:
                raise SessionClosedError("event bus is closed")
            if self._task is not None and not self._task.done():
                return
            # Subscribe before creating the task: a caller that awaits attach
            # can emit immediately, because the row is registered first.
            stream = await self._handle().subscribe()
            self._stream = stream
            self._task = asyncio.create_task(self._dispatch(stream))

    async def _dispatch(self, stream) -> None:
        try:
            while True:
                try:
                    event_name, raw = await stream.next()
                except asyncio.CancelledError:
                    raise
                except SessionClosedError:
                    return
                except ValueError as error:
                    # A malformed envelope is consumed by the engine. Report
                    # it and read the next row; a closed stream is terminal.
                    if self._closed or self._db._generation != self._generation:
                        return
                    self._report(error, None)
                    continue
                except Exception as error:
                    if self._closed or self._db._generation != self._generation:
                        return
                    # A permanent channel failure would spin if we retried.
                    self._report(error, None)
                    return
                try:
                    event = self._event_model().model_validate_json(raw)
                except Exception as error:
                    self._report(error, event_name)
                    continue
                # Snapshot: a callback that detaches itself or another handler
                # must not make this dispatch skip the next entry.
                for callback in list(self._callbacks.get(event_name, ())):
                    if inspect.iscoroutinefunction(callback):
                        asyncio.create_task(self._invoke(callback, event))
                    else:
                        try:
                            callback(event)
                        except Exception as error:
                            self._report(error, event_name)
        except asyncio.CancelledError:
            raise
        except SessionClosedError:
            return
        except Exception as error:
            if self._closed or self._db._generation != self._generation:
                return
            self._report(error, None)
        finally:
            stream.close()

    async def _invoke(self, callback: Callable, event: Event) -> None:
        try:
            await callback(event)
        except asyncio.CancelledError:
            raise
        except Exception as error:
            self._report(error, event.event)

    def _report(self, error: BaseException, event_name: str | None) -> None:
        loop = asyncio.get_running_loop()
        loop.call_exception_handler(
            {
                "message": (
                    f"event dispatch for {self._topic!r} " f"({event_name!r}) failed"
                ),
                "exception": error,
                "topic": self._topic,
                "event": event_name,
            }
        )

    async def attach(
        self, event: str, callback: Callable[[Event[T]], Any]
    ) -> EventHandler:
        """Register ``callback`` for ``event`` and return its handle.

        The subscription is live before this returns, so an ``emit`` after
        ``await attach(...)`` is deliverable without a sleep. Registering the
        same callable twice leaves one registration.
        """
        if not isinstance(event, str):
            raise TypeError("event name must be a string")
        if not callable(callback):
            raise TypeError("callback must be callable")
        await self._ensure_listener()
        handlers = self._callbacks.setdefault(event, [])
        if callback not in handlers:
            handlers.append(callback)
        return EventHandler(self, event, callback)

    async def detach(self, event: str, callback: Callable[[Event[T]], Any]) -> None:
        """Remove the first registration equal to ``callback``; no-op if absent."""
        handlers = self._callbacks.get(event)
        if handlers and callback in handlers:
            handlers.remove(callback)

    @_locked_mutation
    async def emit(self, event: str, payload: T) -> None:
        """Publish one envelope. Inside a transaction it joins that transaction.

        A closed bus refuses before it touches the connection, so no row is
        written after :meth:`close` even when the database is still open. The
        bus lock is held across the write, so ``close`` cannot return while an
        emit is still landing and an emit cannot start after it.
        """
        async with self._bus_lock:
            if self._closed:
                raise SessionClosedError("event bus is closed")
            envelope = Event(event=event, payload=payload).model_dump_json()
            await self._handle().emit(envelope)

    async def close(self) -> None:
        """Stop the dispatch task and close the subscription. Idempotent."""
        async with self._bus_lock:
            self._closed = True
            task, stream = self._task, self._stream
            self._task = self._stream = None
        if stream is not None:
            stream.close()
        # A callback that closes its own bus already runs on the dispatch
        # task; waiting for it there would wait forever.
        if task is not None and task is not asyncio.current_task():
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)


class _EventsPortalMixin:
    """The ``events``/``on``/``off`` portal every ported manager inherits.

    2.5 gives each manager a bus named ``<kind>:<name>`` so two dictionaries
    with different names do not share events. The bus lives on the database
    cache, so two handles for one manager address the same bus, which is what
    the released manager singleton gave.
    """

    @property
    def _event_kind(self) -> str:
        # 2.5's AsyncBeaverBase derives the prefix from the class name:
        # AsyncBeaverDocuments -> "documents", AsyncBeaverDict -> "dict".
        return type(self).__name__.replace("AsyncBeaver", "").lower()

    @property
    def connection(self):
        """The database's bounded raw-SQL view, as 2.5's manager exposed."""
        return self._db.connection

    @property
    def events(self) -> AsyncBeaverEvents:
        # Lock is the one ported manager whose name is `_lock_name`.
        name = getattr(self, "_name", None)
        if name is None:
            name = getattr(self, "_lock_name")
        # The manager bus is deliberately untyped. It carries the user's
        # custom events *and* the automatic mutation payloads
        # (``{"key": key}``, ``{"index": index}``, ...), which are metadata,
        # not the manager's value model. Validating those against ``_model``
        # is what killed a typed manager's listener on 2.5 and in the first
        # 3.0 wheel. A caller who wants a typed payload asks for a typed bus
        # explicitly: ``db.events(name, model=User)``.
        return self._db.events(f"{self._event_kind}:{name}")

    async def on(
        self, event: str, callback: Callable[[Event[Any]], Any]
    ) -> EventHandler:
        """Subscribe to ``event`` on this manager; shorthand for ``events.attach``."""
        return await self.events.attach(event, callback)

    async def off(self, event: str, callback: Callable[[Event[Any]], Any]) -> None:
        """Unsubscribe; shorthand for ``events.detach``."""
        await self.events.detach(event, callback)


class _EventsMixin(_EventsPortalMixin, _LifecycleMixin):
    """The portal plus the 2.5 data-manager lifecycle (not used by lock)."""
