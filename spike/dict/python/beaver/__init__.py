"""Beaver 3.0: the native async engine and its blocking local facade.

The package keeps the released 2.5 import path. The base wheel is the local
database only; ``beaver.server`` and ``beaver.client`` ship beside it behind
the optional ``remote`` extra.
"""

from __future__ import annotations

__version__ = "3.0.0rc1"

import asyncio
import json
import math
import shutil
from pathlib import Path
from tempfile import TemporaryDirectory, TemporaryFile
from typing import IO, Any
from weakref import WeakKeyDictionary, WeakSet

from pydantic import BaseModel

from .backup import CheckpointResult, _copy, restore_database
from ._streams import _ImportReader
from .graphs import AsyncBeaverGraph, Edge
from .locks import AsyncBeaverLock
from .lifecycle import _locked_mutation, _mutation_lock
from .blobs import AsyncBeaverBlob, AsyncBlobBatch, BlobItem
from .channels import AsyncBeaverChannel, ChannelMessage, PubSubEngine
from .events import AsyncBeaverEvents, Event, EventHandler, _EventsMixin
from .sketches import AsyncBeaverSketch, AsyncSketchBatch
from .security import Secret
from .vectors import AsyncBeaverVectors, VectorHit, VectorItem
from .docs import (
    AsyncBeaverDocuments,
    AsyncDocumentsBatch,
    Document,
    DocumentQuery,
    ScoredDocument,
)
from .lists import AsyncBeaverList, AsyncListBatch
from .logs import AsyncBeaverLog, AsyncLogBatch, FieldIndex, LogEntry, QueryPlan
from .queries import Filter, Query, q
from .queues import AsyncBeaverQueue, QueueItem
from .sql import AsyncBeaverConnection, AsyncBeaverCursor, Row

from ._native import (
    BeaverIncompatibleSchemaError,
    AmbiguousSourceError,
    BeaverReadOnlyError,
    CredentialError,
    PublishedNotDurable,
    SqlSpoolLimitError,
    SessionClosedError,
    SnapshotConflictError,
    TransactionTimeoutError,
    is_system_name,
    open_db,
)
from .cache import DummyCache as _DummyCache
from .migrate import BeaverLegacySchemaError
from .errors import BeaverRemoteError, LocalOnlyError

__all__ = [
    "AsyncBeaverDB",
    "BeaverDB",
    "BeaverBridge",
    "connect",
    "AsyncBeaverConnection",
    "AsyncBeaverCursor",
    "AsyncBeaverDict",
    "AsyncBeaverList",
    "AsyncBeaverLog",
    "AsyncBeaverQueue",
    "AsyncBeaverBlob",
    "AsyncBeaverChannel",
    "AsyncBeaverEvents",
    "ChannelMessage",
    "AsyncBeaverGraph",
    "AsyncBeaverLock",
    "AsyncBeaverSketch",
    "AsyncBeaverVectors",
    "AsyncSketchBatch",
    "Edge",
    "Event",
    "EventHandler",
    "AsyncBlobBatch",
    "AsyncBeaverDocuments",
    "AsyncDocumentsBatch",
    "Document",
    "DocumentQuery",
    "ScoredDocument",
    "AsyncListBatch",
    "AsyncLogBatch",
    "AsyncDictBatch",
    "BeaverIncompatibleSchemaError",
    "BeaverLegacySchemaError",
    "BeaverRemoteError",
    "LocalOnlyError",
    "AmbiguousSourceError",
    "BeaverReadOnlyError",
    "BlobItem",
    "CheckpointResult",
    "CredentialError",
    "Dictionary",
    "FieldIndex",
    "Filter",
    "LogEntry",
    "PublishedNotDurable",
    "SqlSpoolLimitError",
    "Query",
    "PubSubEngine",
    "QueryPlan",
    "Secret",
    "VectorHit",
    "VectorItem",
    "QueueItem",
    "Row",
    "SessionClosedError",
    "SnapshotConflictError",
    "TransactionTimeoutError",
    "q",
    "restore_database",
]


class _Scope:
    def __init__(self, tx, parent):
        self.tx = tx
        self.parent = parent
        self.root = (parent.root or parent) if parent is not None else None
        self.handles = parent.handles if parent is not None else WeakKeyDictionary()
        self.sql_cursors = WeakSet()


def _freeze(value):
    """Snapshot factory arguments without merging different Python types."""
    kind = type(value)
    if isinstance(value, dict):
        return kind, frozenset((_freeze(k), _freeze(v)) for k, v in value.items())
    if isinstance(value, (list, tuple)):
        return kind, tuple(_freeze(v) for v in value)
    if isinstance(value, (set, frozenset)):
        return kind, frozenset(_freeze(v) for v in value)
    return kind, value


class AsyncBeaverDB:
    def __init__(
        self,
        db_path: str,
        /,
        *,
        connection_timeout: float | None = None,
        pragma_synchronous: bool = False,
        read_only: bool = False,
        sealed: bool = False,
    ):
        self.path = str(db_path)
        self._timeout = connection_timeout
        self._synchronous = bool(pragma_synchronous)
        self._read_only = bool(read_only)
        self._sealed = bool(sealed)
        if self._sealed and not self._read_only:
            raise ValueError("sealed=True is a read-only contract; pass read_only=True")
        self._db = None
        self._generation = 0
        self._lifecycle = asyncio.Lock()
        self._scopes = {}
        self._handles = WeakKeyDictionary()
        self._manager_cache: dict[tuple[Any, ...], Any] = {}
        self._channel_subscriptions = set()
        self._pubsub_engine: PubSubEngine | None = None
        self._orphan_rollbacks = set()
        self._connection_view: AsyncBeaverConnection | None = None
        self._used_sketches = False
        self._sketch_adds: set[asyncio.Future] = set()

    async def connect(self):
        async with self._lifecycle:
            if self._db is None:
                self._db = await open_db(
                    self.path,
                    self._timeout,
                    self._synchronous,
                    self._read_only,
                    self._sealed,
                )
                for manager in self._manager_cache.values():
                    if isinstance(manager, AsyncBeaverEvents):
                        self._db.mark_events(manager.topic)
        return self

    async def close(self):
        async with self._lifecycle:
            if self._scopes:
                raise RuntimeError("cannot close a database with active transactions")
            native, self._db = self._db, None
            if native is not None and self._used_sketches and not self._read_only:
                try:
                    if self._sketch_adds:
                        await asyncio.wait(self._sketch_adds)
                    await native.flush_sketches()
                except BaseException:
                    # A failed or cancelled flush leaves the open connection
                    # and its pending arenas available to retry.
                    self._db = native
                    raise
            self._used_sketches = False
            self._generation += 1
            engine, self._pubsub_engine = self._pubsub_engine, None
            managers = list(self._manager_cache.values())
            self._manager_cache.clear()
            for subscription in list(self._channel_subscriptions):
                subscription.close()
            self._channel_subscriptions.clear()
            self._handles.clear()
            view, self._connection_view = self._connection_view, None
            failure = None
            if engine is not None:
                await engine._close()
            for manager in managers:
                if isinstance(manager, AsyncBeaverEvents):
                    await manager.close()
            try:
                if view is not None:
                    try:
                        await view.close()
                    except Exception as error:
                        failure = error
                    if not self._read_only:
                        await native.checkpoint_raw_sql()
            except Exception as checkpoint_error:
                if failure is not None:
                    checkpoint_error.add_note(
                        f"SQL cursor close also failed: {failure}"
                    )
                raise
            if self._orphan_rollbacks:
                await asyncio.gather(
                    *(asyncio.shield(rollback) for rollback in self._orphan_rollbacks)
                )
            if failure is not None:
                raise failure

    def _register_channel_subscription(self, subscription):
        self._channel_subscriptions.add(subscription)

    def _unregister_channel_subscription(self, subscription):
        self._channel_subscriptions.discard(subscription)

    @property
    def read_only(self) -> bool:
        """Whether the file was opened for reading only."""
        return self._read_only

    @property
    def connection(self) -> AsyncBeaverConnection:
        """A bounded raw-SQL view on this database's one connection.

        It is not a second handle: statements wait on the same connection lease
        as every manager, and inside ``async with db.transaction()`` they join
        that session. Closing the view does not close the database.
        """
        self._connected()
        view = self._connection_view
        if view is None or view._closed or view._generation != self._generation:
            view = AsyncBeaverConnection(self)
            self._connection_view = view
        return view

    async def __aenter__(self):
        return await self.connect()

    async def __aexit__(self, exc_type, exc_val, exc_tb):
        try:
            await self.close()
        except Exception as error:
            if exc_val is None:
                raise
            exc_val.add_note(f"database close also failed: {error}")

    def singleton(self, cls, name, **kwargs):
        """Return the one manager for ``(cls, name, kwargs)``.

        The key carries every factory argument, as 2.5 ``main`` does after
        issue #43: two calls that ask for different shapes (a dict with a
        secret, a log with declared fields) get their own manager instead of
        silently receiving the first one. This runs on the event loop, so no
        lock is needed.
        """
        key = (cls, name, _freeze(kwargs))
        manager = self._manager_cache.get(key)
        if manager is None:
            manager = cls(name=name, db=self, **kwargs)
            self._manager_cache[key] = manager
        return manager

    def cache(self, key: str = "global"):
        """The 2.5 no-op cache. It performs no I/O and stores nothing."""
        return _DummyCache()

    def dict[T: BaseModel](
        self, name: str, model: type[T] | None = None, secret: str | None = None
    ) -> AsyncBeaverDict[T]:
        return self.singleton(AsyncBeaverDict, name, model=model, secret=secret)

    def list[T: BaseModel](
        self, name: str, model: type[T] | None = None
    ) -> AsyncBeaverList[T]:
        return self.singleton(AsyncBeaverList, name, model=model)

    def queue[T: BaseModel](
        self, name: str, model: type[T] | None = None
    ) -> AsyncBeaverQueue[T]:
        return self.singleton(AsyncBeaverQueue, name, model=model)

    def blob(self, name: str) -> AsyncBeaverBlob:
        return self.singleton(AsyncBeaverBlob, name)

    def graph[T: BaseModel](
        self, name: str, model: type[T] | None = None
    ) -> AsyncBeaverGraph[T]:
        return self.singleton(AsyncBeaverGraph, name, model=model)

    def channel[T: BaseModel](
        self, name: str, model: type[T] | None = None
    ) -> AsyncBeaverChannel[T]:
        return self.singleton(AsyncBeaverChannel, name, model=model)

    def events[T: BaseModel](
        self, name: str, model: type[T] | None = None
    ) -> AsyncBeaverEvents[T]:
        key = (AsyncBeaverEvents, name, _freeze({"model": model}))
        created = key not in self._manager_cache
        bus = self.singleton(AsyncBeaverEvents, name, model=model)
        # 2.5 wrote a mutation's event once the manager's bus existed, even
        # with no callback attached. Mark that boundary in the native hub;
        # before `connect()` the connect path marks every cached bus.
        if created and self._db is not None:
            self._db.mark_events(name)
        return bus

    def graphs[T: BaseModel](
        self, name: str, model: type[T] | None = None
    ) -> AsyncBeaverGraph[T]:
        return self.singleton(AsyncBeaverGraph, name, model=model)

    def lock(
        self,
        name: str,
        timeout: float | None = None,
        lock_ttl: float = 60.0,
        poll_interval: float = 0.1,
    ) -> AsyncBeaverLock:
        return AsyncBeaverLock(name, self, timeout, lock_ttl, poll_interval)

    def docs[T: BaseModel](
        self, name: str, model: type[T] | None = None
    ) -> AsyncBeaverDocuments[T]:
        return self.singleton(AsyncBeaverDocuments, name, model=model)

    def sketch(
        self,
        name: str,
        *,
        capacity: int | None = None,
        membership: float | None = None,
        count: float | None = None,
        error_rate: float | None = None,
        encoding: str = "raw",
        flush_every: int | None = None,
    ) -> AsyncBeaverSketch:
        return self.singleton(
            AsyncBeaverSketch,
            name,
            capacity=capacity,
            membership=membership,
            count=count,
            error_rate=error_rate,
            encoding=encoding,
            flush_every=flush_every,
        )

    def vectors(
        self,
        name: str,
        model: type[BaseModel] | None = None,
        *,
        dim: int | None = None,
        metric: str | None = None,
        exact_bytes: int | None = None,
    ) -> AsyncBeaverVectors:
        return self.singleton(
            AsyncBeaverVectors,
            name,
            model=model,
            dim=dim,
            metric=metric,
            exact_bytes=exact_bytes,
        )

    def log[T: BaseModel](
        self,
        name: str,
        model: type[T] | None = None,
        indexed: list[str] | None = None,
    ) -> AsyncBeaverLog[T]:
        return self.singleton(AsyncBeaverLog, name, model=model, indexed=indexed)

    def _connected(self):
        if self._db is None:
            raise SessionClosedError("database is not connected")
        return self._db

    async def indexes(self) -> dict[tuple[str, str], list[FieldIndex]]:
        """Report persisted field indexes keyed by (kind, collection name)."""
        native = self._connected()
        scope = self._scopes.get(asyncio.current_task())
        reports = await (native if scope is None else scope.tx).indexes()
        return {
            key: [FieldIndex(*row) for row in rows] for key, rows in reports.items()
        }

    async def pubsub_engine(self) -> PubSubEngine:
        """Return this open database's shared queue-style pubsub adapter."""
        self._connected()
        if self._pubsub_engine is None:
            self._pubsub_engine = PubSubEngine(self)
            await self._pubsub_engine.start()
        return self._pubsub_engine

    async def synchronous(self) -> int:
        """The SQLite synchronous level: 1 for NORMAL, 2 for FULL."""
        return await self._connected().synchronous()

    def _maintenance_handle(self):
        if asyncio.current_task() in self._scopes:
            raise RuntimeError(
                "finish the active transaction before database maintenance"
            )
        return self._connected()

    async def backup(self, destination: str | Path) -> None:
        """Publish a private copy of the committed database to a new file."""
        native = self._maintenance_handle()
        await _copy(lambda token: native.backup(str(destination), token))

    async def checkpoint(self, mode: str = "passive") -> CheckpointResult:
        """Run a WAL checkpoint and return SQLite's busy flag and frame counts."""
        busy, log, checkpointed = await self._maintenance_handle().checkpoint(mode)
        return CheckpointResult(busy, log, checkpointed)

    def transaction(self, *, timeout: float | None = None, write: bool = True):
        return _Transaction(self, timeout, write)

    def _release_orphan(self, task):
        scope = self._scopes.pop(task, None)
        if scope is None:
            return
        root = scope.root or scope
        root.handles.clear()

        async def rollback_orphan():
            current = scope
            while current is not None:
                await asyncio.gather(
                    *(cursor.close() for cursor in current.sql_cursors),
                    return_exceptions=True,
                )
                current = current.parent
            await root.tx.finish(False)

        completion = asyncio.create_task(rollback_orphan())
        self._orphan_rollbacks.add(completion)
        completion.add_done_callback(self._orphan_finished)

    def _orphan_finished(self, completion):
        self._orphan_rollbacks.discard(completion)
        completion.result()


class _Transaction:
    def __init__(self, db, timeout, write):
        self.db = db
        self._timeout = timeout
        self._write = write
        self._owner = None
        self._scope = None

    async def __aenter__(self):
        if self._owner is not None:
            raise RuntimeError("transaction context is already active")
        db = self.db
        task = asyncio.current_task()
        parent = db._scopes.get(task)
        if parent is not None:
            tx = await parent.tx.nested()
        else:
            native = db._connected()
            tx = await native.transaction(self._write, self._timeout)
            if db._db is not native:
                await _rollback(tx)
                raise SessionClosedError(
                    "database closed during transaction acquisition"
                )
            task.add_done_callback(db._release_orphan)
        scope = _Scope(tx, parent)
        db._scopes[task] = scope
        self._owner = task
        self._scope = scope
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb):
        db, owner, scope = self.db, self._owner, self._scope
        if owner is not asyncio.current_task() or db._scopes.get(owner) is not scope:
            raise SessionClosedError(
                "transaction must exit in its owning task and scope"
            )
        try:
            if exc_type is None:
                try:
                    await asyncio.gather(
                        *(cursor.close() for cursor in scope.sql_cursors)
                    )
                    await scope.tx.finish(True)
                except (Exception, asyncio.CancelledError):
                    try:
                        await _rollback(scope.tx)
                    except SessionClosedError:
                        # The engine already completed the commit or its rollback.
                        pass
                    raise
            else:
                try:
                    results = await asyncio.gather(
                        *(cursor.close() for cursor in scope.sql_cursors),
                        return_exceptions=True,
                    )
                    for result in results:
                        if isinstance(result, BaseException):
                            exc_val.add_note(f"SQL cursor close also failed: {result}")
                finally:
                    try:
                        await _rollback(scope.tx)
                    except SessionClosedError:
                        # An interrupted SQLite write may already have rolled back.
                        pass
        finally:
            self._owner = self._scope = None
            if scope.parent is None:
                owner.remove_done_callback(db._release_orphan)
                del db._scopes[owner]
                scope.handles.clear()
            else:
                db._scopes[owner] = scope.parent


async def _rollback(tx):
    # Keep a strong reference and wait even if the owner is canceled again.
    completion = tx.finish(False)
    canceled = False
    while not completion.done():
        try:
            await asyncio.shield(completion)
        except asyncio.CancelledError:
            canceled = True
    completion.result()
    if canceled:
        raise asyncio.CancelledError


def _key(key):
    if not isinstance(key, str):
        raise TypeError("key must be a string")
    return key


def _validate_format(format):
    if format not in ("json", "jsonl"):
        raise ValueError("format must be 'json' or 'jsonl'")


class AsyncBeaverDict[T: BaseModel](_EventsMixin):
    def __init__(
        self,
        name: str,
        db: AsyncBeaverDB,
        model: type[T] | None = None,
        secret: str | None = None,
    ):
        if not isinstance(name, str):
            raise TypeError("name must be a string")
        if secret is not None and not isinstance(secret, str):
            raise TypeError("secret must be a string")
        self._db = db
        self._name = name
        self._model = model
        self._secret = secret
        self._init_lifecycle()

    def is_system(self) -> bool:
        """Whether this name is one of the engine's reserved system rows."""
        return is_system_name(self._name)

    async def _handle(self):
        db = self._db
        native = db._connected()
        scope = db._scopes.get(asyncio.current_task())
        if self._secret is None:
            owner = scope.tx if scope is not None else native
            return owner.dict(self._name)
        handle = db._handles.get(self)
        if scope is not None:
            if handle is None:
                handle = scope.handles.get(self)
                if handle is None:
                    handle = await (scope.root or scope).tx.encrypted_dict(
                        self._name, self._secret
                    )
                    scope.handles[self] = handle
            return handle.in_session(scope.tx)
        if handle is None:
            handle = await native.encrypted_dict(self._name, self._secret)
            if db._db is not native:
                raise SessionClosedError("database closed during authentication")
            db._handles[self] = handle
        return handle

    def _serialize(self, value):
        if isinstance(value, BaseModel):
            raw = value.model_dump_json()
        else:
            raw = json.dumps(value, allow_nan=False)
        if self._model is not None:
            return self._model.model_validate_json(raw).model_dump_json()
        return raw

    def _deserialize(self, raw):
        if self._model is not None:
            return self._model.model_validate_json(raw)
        return json.loads(raw)

    async def set(self, key: str, value: T, ttl_seconds: float | None = None) -> None:
        key = _key(key)
        raw = self._serialize(value)
        await (await self._handle()).set(key, raw, ttl_seconds)

    async def get(self, key: str) -> T:
        key = _key(key)
        return self._deserialize(await (await self._handle()).get(key))

    async def fetch(self, key: str, default: Any = None) -> T | Any:
        key = _key(key)
        try:
            raw = await (await self._handle()).get(key)
        except KeyError:
            return default
        return self._deserialize(raw)

    @_locked_mutation
    async def pop(self, key: str, default: Any = None) -> T | Any:
        key = _key(key)
        # Validate the stored value before deleting it. A Python default can be
        # any object, including one that cannot be represented as JSON.
        async with self._db.transaction():
            handle = await self._handle()
            try:
                raw = await handle.get(key, self._internal_lock._handle())
            except KeyError:
                return default
            value = self._deserialize(raw)
            await handle.delete(key)
            return value

    @_locked_mutation
    async def delete(self, key: str) -> None:
        key = _key(key)
        await (await self._handle()).delete(key)

    async def contains(self, key: str) -> bool:
        key = _key(key)
        return await (await self._handle()).contains(key)

    async def count(self) -> int:
        return await (await self._handle()).count()

    @_locked_mutation
    async def clear(self) -> None:
        await (await self._handle()).clear()

    def __aiter__(self):
        return self.keys()

    async def _rows(self, page_method):
        db = self._db
        scope = db._scopes.get(asyncio.current_task())
        generation = db._generation

        def check_scope():
            if db._generation != generation:
                raise SessionClosedError("database closed during iteration")
            if db._scopes.get(asyncio.current_task()) is not scope:
                raise SessionClosedError("iterator cannot change transaction scope")

        after = None
        while True:
            check_scope()
            handle = await self._handle()
            rows = await getattr(handle, page_method)(after)
            del handle
            if not rows:
                return
            for row in rows:
                check_scope()
                yield row
            after = rows[-1] if page_method == "keys_page" else rows[-1][0]

    async def keys(self):
        async for key in self._rows("keys_page"):
            yield key

    async def items(self):
        async for key, raw in self._rows("items_page"):
            yield key, self._deserialize(raw)

    async def values(self):
        async for _, value in self.items():
            yield value

    def batched(self) -> AsyncDictBatch[T]:
        return AsyncDictBatch(self)

    async def dump(
        self, fp: IO[str] | None = None, format: str = "json", indent: int = 2
    ) -> dict | None:
        _validate_format(format)
        if format == "jsonl" and fp is None:
            raise ValueError("JSONL format requires fp.")
        handle = await self._handle()
        with TemporaryDirectory() as directory:
            snapshot = Path(directory) / "snapshot"
            await handle.export_file(format, snapshot)
            with snapshot.open(encoding="utf-8") as stream:
                if format == "json":
                    result = json.load(stream)
                    if self._model is not None:
                        for record in result["items"]:
                            record["value"] = json.loads(
                                self._serialize(record["value"])
                            )
                    if fp is None:
                        return result
                    fp.write(json.dumps(result, indent=indent))
                elif self._model is None:
                    shutil.copyfileobj(stream, fp)
                else:
                    # Validate all values before publishing to the supplied stream.
                    with TemporaryFile("w+", encoding="utf-8") as staged:
                        for line in stream:
                            record = json.loads(line)
                            record["value"] = json.loads(
                                self._serialize(record["value"])
                            )
                            staged.write(json.dumps(record) + "\n")
                        staged.seek(0)
                        shutil.copyfileobj(staged, fp)

    async def load(
        self, fp: IO[str], format: str = "json", strategy: str = "overwrite"
    ) -> None:
        _validate_format(format)
        if strategy not in ("overwrite", "append"):
            raise ValueError("strategy must be 'append' or 'overwrite'")
        if self._model is not None:
            fp = _TypedImport(fp, format, self._serialize)
            format = "jsonl"
        handle = await self._handle()
        reader = _ImportReader(fp)
        try:
            await handle.import_stream(format, strategy, reader)
        except asyncio.CancelledError:
            reader.canceled = True
            raise


class _ImportObject(dict):
    def __init__(self, pairs):
        super().__init__(pairs)
        self.items_fields = sum(key == "items" for key, _ in pairs)


class _TypedImport:
    """Normalize model values as the engine reads its atomic import stream."""

    def __init__(self, fp, format, serialize):
        self._records = self._normalize(fp, format, serialize)
        self._pending = ""
        self._offset = 0

    @staticmethod
    def _normalize(fp, format, serialize):
        if format == "json":
            document = json.load(fp, object_pairs_hook=_ImportObject)
            if not isinstance(document, _ImportObject) or not isinstance(
                document.get("items"), list
            ):
                raise ValueError("dictionary dump requires an items array")
            if document.items_fields != 1:
                raise ValueError("duplicate items field")
            records = iter(document["items"])
        else:
            records = (json.loads(line) for line in fp if line.strip())
        for record in records:
            if (
                not isinstance(record, dict)
                or not isinstance(record.get("key"), str)
                or "value" not in record
            ):
                raise ValueError("dictionary entry requires a string key and a value")
            yield '{"key":' + json.dumps(record["key"]) + ',"value":' + serialize(
                record["value"]
            ) + "}\n"

    def read(self, size):
        if self._offset == len(self._pending):
            self._pending = next(self._records, "")
            self._offset = 0
        start = self._offset
        self._offset = min(start + size, len(self._pending))
        return self._pending[start : self._offset]


class AsyncDictBatch[T: BaseModel]:
    def __init__(self, manager: AsyncBeaverDict[T]):
        self._manager = manager
        self._entries = []

    def set(self, key: str, value: T, ttl_seconds: float | None = None) -> None:
        _key(key)
        if ttl_seconds is not None and (
            not isinstance(ttl_seconds, (int, float))
            or not math.isfinite(ttl_seconds)
            or ttl_seconds <= 0
        ):
            raise ValueError("ttl_seconds must be finite and positive")
        self._entries.append((key, self._manager._serialize(value), ttl_seconds))

    def __setitem__(self, key: str, value: T) -> None:
        self.set(key, value)

    async def __aenter__(self):
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb):
        entries, self._entries = self._entries, []
        if exc_type is None and entries:
            manager = self._manager
            # A standalone plaintext batch can hold the SQLite writer for
            # its whole mutation. Keep the existing manager lock path for
            # explicit ownership, active scopes, and queued clients.
            if (
                type(manager) is AsyncBeaverDict
                and manager._secret is None
                and not manager._db.read_only
                and asyncio.current_task() not in manager._db._scopes
                and not manager._internal_lock._acquired
            ):
                handle = await manager._handle()
                if await handle.try_unleased_batch(entries):
                    return
            async with _mutation_lock(manager):
                await (await manager._handle()).set_batch(entries)


Dictionary = AsyncBeaverDict


from .sync import BeaverBridge, BeaverDB, connect
