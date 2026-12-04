"""Blocking local Python API over AsyncBeaverDB's native engine."""

from __future__ import annotations

import asyncio
import inspect
import threading
from concurrent.futures import Future
from functools import wraps

from . import AsyncBeaverDB, EventHandler, SessionClosedError, VectorItem
from .events import AsyncBeaverEvents
from .sql import AsyncBeaverConnection, AsyncBeaverCursor

#: Fluent builders set this marker. They implement ``__await__`` for async
#: callers, but the sync bridge must return them unexecuted so they can be
#: chained and iterated. Both the native DocumentQuery and the remote client's
#: builder carry it, which keeps this module free of an httpx import.
BUILDER_MARKER = "_beaver_builder"


def _is_builder(value):
    return getattr(value, BUILDER_MARKER, False) is True


async def _invoke(call):
    try:
        result = call()
        if inspect.isawaitable(result) and not _is_builder(result):
            result = await result
        return True, result
    except BaseException as error:
        # Keep the original exception, including asyncio.CancelledError. A
        # KeyboardInterrupt raised by user code must not stop the reactor.
        return False, error


async def _close_database(callers, db):
    """Retire dead callers and finish abandoned scopes before closing.

    A caller thread that exited inside a transaction leaves its worker task
    owning the scope. Cancelling that task runs the engine's orphan callback,
    which pops the scope and schedules the rollback, and both must finish
    before db.close, which refuses to run while a scope is registered.
    """
    callers._reap()
    if callers.retiring:
        await asyncio.gather(*tuple(callers.retiring), return_exceptions=True)
    if db._orphan_rollbacks:
        await asyncio.gather(*tuple(db._orphan_rollbacks), return_exceptions=True)
    ok, value = await _invoke(db.close)
    if ok:
        callers._cancel_reaper()
    return ok, value


class _Callers:
    """Loop-owned worker tasks keyed by Thread objects, whose IDs can be reused."""

    def __init__(self, loop, keep_worker):
        self.loop = loop
        self.keep_worker = keep_worker
        self.workers = {}
        self.retiring = set()
        self.reaper = None

    def _reap(self):
        for owner, (_, task) in tuple(self.workers.items()):
            if not owner.is_alive():
                del self.workers[owner]
                self.retiring.add(task)
                task.add_done_callback(self.retiring.discard)
                task.cancel()
        if self.workers and self.reaper is None:
            self.reaper = self.loop.call_later(0.05, self._reap_idle)

    def _reap_idle(self):
        self.reaper = None
        self._reap()

    def _cancel_reaper(self):
        if self.reaper is not None:
            self.reaper.cancel()
            self.reaper = None

    def _dispatch(self, owner, operation, future):
        self._reap()
        worker = self.workers.get(owner)
        if worker is None:
            queue = asyncio.Queue()
            worker = self.workers[owner] = (
                queue,
                self.loop.create_task(self._worker(owner, queue)),
            )
            if self.reaper is None:
                self.reaper = self.loop.call_later(0.05, self._reap_idle)
        worker[0].put_nowait((operation, future))

    async def _worker(self, owner, queue):
        while owner in self.workers:
            operation, future = await queue.get()
            result = await _invoke(operation)
            if owner in self.workers and queue.empty() and not self.keep_worker():
                del self.workers[owner]
                if not self.workers and self.reaper is not None:
                    self.reaper.cancel()
                    self.reaper = None
            future.set_result(result)

    @staticmethod
    def _result(future):
        ok, value = future.result()
        if not ok:
            raise value
        return value


class _Reactor(_Callers):
    def __init__(self):
        super().__init__(asyncio.new_event_loop(), lambda: not self.closed)
        self.thread = threading.Thread(
            target=self._serve, name="BeaverDB-Reactor", daemon=True
        )
        self.state = threading.Lock()
        self.closing = self.closed = False
        self.pending = set()
        self.thread.start()

    def _serve(self):
        asyncio.set_event_loop(self.loop)
        try:
            self.loop.run_forever()
            self.workers.clear()
            if self.reaper is not None:
                self.reaper.cancel()
            tasks = asyncio.all_tasks(self.loop)
            for task in tasks:
                task.cancel()
            if tasks:
                self.loop.run_until_complete(
                    asyncio.gather(*tasks, return_exceptions=True)
                )
            self.loop.run_until_complete(self.loop.shutdown_asyncgens())
            self.loop.run_until_complete(self.loop.shutdown_default_executor())
        finally:
            self.loop.close()

    def _check_thread(self):
        if threading.current_thread() is self.thread:
            raise RuntimeError(
                "synchronous Beaver calls cannot run on their own reactor"
            )

    def call(self, operation):
        self._check_thread()
        owner = threading.current_thread()
        future = Future()
        with self.state:
            if self.closed:
                raise SessionClosedError("synchronous database is closed")
            # A close may be refused while a transaction is active. Its
            # owner can still submit __aexit__ while that decision is pending.
            self.pending.add(future)
            self.loop.call_soon_threadsafe(self._dispatch, owner, operation, future)
        try:
            return self._result(future)
        finally:
            with self.state:
                self.pending.discard(future)

    def close(self, db):
        self._check_thread()

        async def shutdown():
            ok, value = await _close_database(self, db)
            return db._db is None, (ok, value)

        with self.state:
            if self.closed:
                return
            if self.closing:
                raise SessionClosedError("synchronous database is closing")
            self.closing = True
            future = asyncio.run_coroutine_threadsafe(shutdown(), self.loop)
        terminal, (ok, value) = future.result()
        if terminal:
            self.stop()
        else:
            with self.state:
                self.closing = False
        if not ok:
            raise value

    def stop(self):
        with self.state:
            self.closed = True
            self.loop.call_soon_threadsafe(self.loop.stop)
        self.thread.join()
        with self.state:
            self.workers.clear()
            for future in self.pending:
                if not future.done():
                    future.set_result(
                        (False, SessionClosedError("synchronous database is closed"))
                    )


class _ExternalLoop(_Callers):
    def __init__(self, loop, target):
        # Outside a transaction the borrowed loop does not need an idle task.
        db = target if isinstance(target, AsyncBeaverDB) else None
        super().__init__(
            loop, lambda: db is not None and asyncio.current_task() in db._scopes
        )

    def call(self, operation):
        try:
            caller_loop = asyncio.get_running_loop()
        except RuntimeError:
            caller_loop = None
        if caller_loop is self.loop:
            raise RuntimeError(
                "synchronous Beaver calls cannot run on their own reactor"
            )
        if not self.loop.is_running():
            raise SessionClosedError("bridge event loop is not running")
        future = Future()
        self.loop.call_soon_threadsafe(
            self._dispatch, threading.current_thread(), operation, future
        )
        return self._result(future)

    def close(self, db):
        try:
            caller_loop = asyncio.get_running_loop()
        except RuntimeError:
            caller_loop = None
        if caller_loop is self.loop:
            raise RuntimeError(
                "synchronous Beaver calls cannot run on their own reactor"
            )
        if not self.loop.is_running():
            raise SessionClosedError("bridge event loop is not running")
        future = asyncio.run_coroutine_threadsafe(_close_database(self, db), self.loop)
        ok, value = future.result()
        if not ok:
            raise value


class _SyncIteratorBridge:
    def __init__(self, async_iter, reactor):
        self._async_iter = async_iter
        self._reactor = reactor
        self._done = False

    def __iter__(self):
        return self

    def __next__(self):
        if self._done:
            raise StopIteration
        try:
            return self._reactor.call(lambda: anext(self._async_iter))
        except StopAsyncIteration:
            self._done = True
            raise StopIteration from None

    def close(self):
        if not self._done:
            close = getattr(self._async_iter, "aclose", None)
            if close is not None:
                self._reactor.call(close)
            self._done = True


class BeaverBridge:
    """Adapt async methods, contexts and iterators using one reactor.

    Based on the released Python bridge. Attribute resolution and synchronous
    builder methods run on the reactor too, and only handles cross wrapped.
    """

    __slots__ = ("_async_obj", "_reactor")

    def __init__(self, async_obj, loop):
        self._async_obj = async_obj
        self._reactor = (
            _ExternalLoop(loop, async_obj)
            if isinstance(loop, asyncio.AbstractEventLoop)
            else loop
        )

    def _wrap(self, value):
        if value is self._async_obj:
            return self
        if isinstance(value, AsyncBeaverEvents):
            return _SyncEvents(value, self._reactor)
        if (
            _is_builder(value)
            or isinstance(value, EventHandler)
            or hasattr(value, "__aenter__")
            and not inspect.isasyncgen(value)
        ):
            return BeaverBridge(value, self._reactor)
        if hasattr(value, "__anext__"):
            return _SyncIteratorBridge(value, self._reactor)
        if hasattr(value, "__aiter__"):
            return BeaverBridge(value, self._reactor)
        return value

    def _run(self, operation):
        return self._wrap(self._reactor.call(operation))

    def _sql_property(self, name):
        if isinstance(self._async_obj, (AsyncBeaverConnection, AsyncBeaverCursor)):
            return isinstance(getattr(type(self._async_obj), name, None), property)
        return False

    def __setattr__(self, name, value):
        if name in BeaverBridge.__slots__:
            object.__setattr__(self, name, value)
        elif self._sql_property(name):
            self._reactor.call(lambda: setattr(self._async_obj, name, value))
        else:
            raise AttributeError(name)

    def __getattr__(self, name):
        if name.startswith("_"):
            raise AttributeError(name)
        attr = self._reactor.call(lambda: getattr(self._async_obj, name))
        if self._sql_property(name):
            return attr
        if not (inspect.ismethod(attr) or inspect.isfunction(attr)):
            return self._wrap(attr)

        @wraps(attr)
        def wrapper(*args, **kwargs):
            def unwrap(value):
                return value._async_obj if isinstance(value, BeaverBridge) else value

            return self._run(
                lambda: attr(
                    *(unwrap(arg) for arg in args),
                    **{key: unwrap(value) for key, value in kwargs.items()},
                )
            )

        return wrapper

    def __repr__(self):
        try:
            return self._reactor.call(lambda: repr(self._async_obj))
        except (RuntimeError, SessionClosedError):
            return f"<BeaverBridge wrapping {type(self._async_obj).__name__}>"

    def close(self):
        if isinstance(self._async_obj, AsyncBeaverDB):
            return self._reactor.close(self._async_obj)
        return self._run(lambda: self._async_obj.close())

    def __enter__(self):
        if not hasattr(self._async_obj, "__aenter__"):
            raise TypeError(
                f"{type(self._async_obj).__name__} is not a context manager"
            )
        return self._run(self._async_obj.__aenter__)

    def __exit__(self, exc_type, exc_val, exc_tb):
        if isinstance(self._async_obj, AsyncBeaverDB):
            try:
                self.close()
            except Exception as error:
                if exc_val is None:
                    raise
                exc_val.add_note(f"database close also failed: {error}")
            return False
        return self._run(lambda: self._async_obj.__aexit__(exc_type, exc_val, exc_tb))

    def __len__(self):
        if hasattr(self._async_obj, "__len__"):
            return self._run(lambda: len(self._async_obj))
        if hasattr(self._async_obj, "count"):
            return self.count()
        raise TypeError(f"{type(self._async_obj).__name__} has no len()")

    def __getitem__(self, key):
        if hasattr(self._async_obj, "get"):
            return self.get(key)
        raise TypeError(f"{type(self._async_obj).__name__} is not subscriptable")

    def __setitem__(self, key, value):
        if hasattr(self._async_obj, "set"):
            self.set(key, value)
            return
        raise TypeError(
            f"{type(self._async_obj).__name__} does not support item assignment"
        )

    def __delitem__(self, key):
        if hasattr(self._async_obj, "delete"):
            self.delete(key)
            return
        raise TypeError(
            f"{type(self._async_obj).__name__} does not support item deletion"
        )

    def __contains__(self, key):
        return hasattr(self._async_obj, "contains") and self.contains(key)

    def __iter__(self):
        if not hasattr(self._async_obj, "__aiter__"):
            raise TypeError(f"{type(self._async_obj).__name__} is not iterable")
        return _SyncIteratorBridge(
            self._reactor.call(self._async_obj.__aiter__), self._reactor
        )


class _SyncEvents(BeaverBridge):
    __slots__ = ()

    def _event_portal(self):
        bus = self._async_obj
        # 2.5 inherits these methods from a manager with topic events:<name>.
        return self._wrap(
            self._reactor.call(lambda: bus._db.events(f"events:{bus.name}", bus._model))
        )

    def on(self, event, callback):
        return self._event_portal().attach(event, callback)

    def off(self, event, callback):
        return self._event_portal().detach(event, callback)


class _SyncVectors(BeaverBridge):
    __slots__ = ()

    def near(
        self, vector, k=10, candidate_ids=None, filters=None, metric=None, method="auto"
    ):
        if metric is not None or method not in ("auto", "exact"):
            raise ValueError(
                "native vector search supports auto or exact with the collection metric"
            )
        hits, _ = self._reactor.call(
            lambda: self._async_obj.near(
                vector, k, candidate_ids, filters, exact=method == "exact"
            )
        )
        return [
            VectorItem(
                id=hit.id, vector=hit.vector, metadata=hit.metadata, score=hit.score
            )
            for hit in hits
        ]


class BeaverDB:
    """Open a blocking local database using the Rust-backed async engine."""

    _delegated = frozenset(
        {
            "backup",
            "cache",
            "checkpoint",
            "connection",
            "graphs",
            "indexes",
            "path",
            "read_only",
            "synchronous",
        }
    )

    def __init__(
        self,
        db_path: str,
        /,
        *,
        connection_timeout: float | None = 30.0,
        cache_timeout: float = 0.0,
        pragma_wal: bool = True,
        pragma_synchronous: bool = False,
        pragma_temp_memory: bool = True,
        pragma_mmap_size: int = 256 * 1024 * 1024,
        read_only: bool = False,
        sealed: bool = False,
    ):
        if (cache_timeout, pragma_wal, pragma_temp_memory, pragma_mmap_size) != (
            0.0,
            True,
            True,
            256 * 1024 * 1024,
        ):
            raise ValueError(
                "the native engine does not support custom cache, WAL, temp-memory or mmap options"
            )
        reactor = self._reactor = _Reactor()

        async def open_database():
            db = AsyncBeaverDB(
                db_path,
                connection_timeout=connection_timeout,
                pragma_synchronous=pragma_synchronous,
                read_only=read_only,
                sealed=sealed,
            )
            return await db.connect()

        try:
            self._async_db = reactor.call(open_database)
        except BaseException:
            reactor.stop()
            raise
        self._bridge = BeaverBridge(self._async_db, reactor)

    def __getattr__(self, name):
        if name in self._delegated:
            return getattr(self._bridge, name)
        raise AttributeError(name)

    def dict(self, name, model=None, secret=None):
        return self._bridge.dict(name, model, secret)

    def log(self, name, model=None, indexed=None):
        return self._bridge.log(name, model, indexed)

    def list(self, name, model=None):
        return self._bridge.list(name, model)

    def queue(self, name, model=None):
        return self._bridge.queue(name, model)

    def docs(self, name, model=None):
        return self._bridge.docs(name, model)

    def graph(self, name, model=None):
        return self._bridge.graph(name, model)

    def channel(self, name, model=None):
        return self._bridge.channel(name, model)

    def events(self, name, model=None):
        return self._bridge.events(name, model)

    def blob(self, name, model=None):
        # The released blob accepts a model but always stores raw bytes.
        return self._bridge.blob(name)

    def lock(self, name, timeout=None, ttl=60.0, poll_interval=0.1):
        return self._bridge.lock(name, timeout, ttl, poll_interval)

    def sketch(self, name, capacity=None, error_rate=None, model=None, **options):
        if model is not None:
            options.setdefault("encoding", "json")
        return self._bridge.sketch(
            name, capacity=capacity, error_rate=error_rate, **options
        )

    def vectors(self, name, model=None, *, dim=None, metric=None, exact_bytes=None):
        manager = self._reactor.call(
            lambda: self._async_db.vectors(
                name, model, dim=dim, metric=metric, exact_bytes=exact_bytes
            )
        )
        return _SyncVectors(manager, self._reactor)

    def transaction(self, *, timeout=None, write=True):
        return self._bridge.transaction(timeout=timeout, write=write)

    def close(self):
        self._reactor.close(self._async_db)

    def __enter__(self):
        self._reactor.call(lambda: None)
        return self

    def __exit__(self, exc_type, exc_val, exc_tb):
        try:
            self.close()
        except Exception as error:
            if exc_val is None:
                raise
            exc_val.add_note(f"database close also failed: {error}")


def connect(source, *, sync=True, api_key=None):
    """Select the client for a local path or an HTTP(S) URL.

    Remote sources need the ``remote`` extra. The import stays lazy so the base
    wheel never imports FastAPI or httpx.
    """
    if str(source).startswith(("http://", "https://")):
        from .client import AsyncBeaverClient, BeaverClient

        return (
            BeaverClient(str(source), api_key=api_key)
            if sync
            else AsyncBeaverClient(str(source), api_key=api_key)
        )
    return BeaverDB(source) if sync else AsyncBeaverDB(source)
