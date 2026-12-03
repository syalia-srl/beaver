"""Blocking local Python API over AsyncBeaverDB's native engine."""

from __future__ import annotations

import asyncio
import inspect
import threading
from concurrent.futures import Future
from functools import wraps

from . import AsyncBeaverDB, DocumentQuery, EventHandler, SessionClosedError, VectorItem


async def _invoke(call):
    try:
        result = call()
        if inspect.isawaitable(result) and not isinstance(result, DocumentQuery):
            result = await result
        return True, result
    except BaseException as error:
        # Keep the original exception, including asyncio.CancelledError. A
        # KeyboardInterrupt raised by user code must not stop the reactor.
        return False, error


class _Reactor:
    def __init__(self):
        self.loop = asyncio.new_event_loop()
        self.thread = threading.Thread(
            target=self._serve, name="BeaverDB-Reactor", daemon=True
        )
        self.state = threading.Lock()
        self.closing = self.closed = False
        self.workers = {}
        self.pending = set()
        self.thread.start()

    def _serve(self):
        asyncio.set_event_loop(self.loop)
        try:
            self.loop.run_forever()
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

    @staticmethod
    def _result(future):
        ok, value = future.result()
        if not ok:
            raise value
        return value

    def _dispatch(self, owner, operation, future):
        queue = self.workers.get(owner)
        if queue is None:
            queue = asyncio.Queue()
            self.workers[owner] = queue
            asyncio.create_task(self._worker(queue))
        queue.put_nowait((operation, future))

    async def _worker(self, queue):
        # The async engine associates transactions, locks and some iterators
        # with current_task(). One task per calling thread keeps that identity
        # across blocking calls and stops different threads sharing ownership.
        while not self.closed:
            operation, future = await queue.get()
            future.set_result(await _invoke(operation))

    def close(self, db):
        self._check_thread()

        async def shutdown():
            result = await _invoke(db.close)
            return db._db is None, result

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


class _ExternalLoop:
    def __init__(self, loop):
        self.loop = loop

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
        future = asyncio.run_coroutine_threadsafe(_invoke(operation), self.loop)
        return _Reactor._result(future)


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

    def __init__(self, async_obj, loop):
        self._async_obj = async_obj
        self._reactor = (
            _ExternalLoop(loop) if isinstance(loop, asyncio.AbstractEventLoop) else loop
        )

    def _wrap(self, value):
        if value is self._async_obj:
            return self
        if (
            isinstance(value, (DocumentQuery, EventHandler))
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

    def __getattr__(self, name):
        if name.startswith("_"):
            raise AttributeError(name)
        attr = self._reactor.call(lambda: getattr(self._async_obj, name))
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

    def __enter__(self):
        if not hasattr(self._async_obj, "__aenter__"):
            raise TypeError(
                f"{type(self._async_obj).__name__} is not a context manager"
            )
        return self._run(self._async_obj.__aenter__)

    def __exit__(self, exc_type, exc_val, exc_tb):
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


class _SyncVectors(BeaverBridge):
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
    """Select the blocking or async client for a local SQLite path."""
    if str(source).startswith(("http://", "https://")):
        raise ValueError("the native Python wheel supports local databases only")
    return BeaverDB(source) if sync else AsyncBeaverDB(source)
