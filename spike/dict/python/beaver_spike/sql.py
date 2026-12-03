"""A bounded, local view of the engine's one SQLite connection.

2.5 exposed ``db.connection`` as an ``aiosqlite.Connection``. 3.0 keeps one
connection behind the Rust engine, so this module mirrors the part of the
``aiosqlite`` lifecycle applications use for their own tables: await/context
cursors, ``execute``/``executemany``/``executescript``, fetch and iteration.

The view never opens a second connection and never owns a transaction. Inside
an explicit ``db.transaction()`` in the current task every statement joins that
session; outside one SQLite's autocommit behaviour applies. The Rust core
denies transaction control, ``ATTACH``, pragma writes and writes to beaver's
``__beaver_*`` tables.
"""

from __future__ import annotations

import asyncio
import sqlite3
from collections.abc import AsyncIterator, Callable, Coroutine, Iterable, Sequence
from functools import wraps
from weakref import WeakSet
from typing import Any

from ._native import SessionClosedError

__all__ = ["AsyncBeaverConnection", "AsyncBeaverCursor", "Row"]


class Row(Sequence[Any]):
    """The mapping row returned when ``row_factory`` is ``sqlite3.Row``.

    ``sqlite3.Row`` cannot be constructed by hand, so the raw connection uses
    this equivalent: integer and name indexing, ``keys()``, iteration, length
    and equality with another row or a sequence.
    """

    __slots__ = ("_keys", "_values", "_index")

    def __init__(self, keys: Iterable[str], values: Iterable[Any]) -> None:
        self._keys = tuple(keys)
        self._values = tuple(values)
        self._index = {}
        for index, key in enumerate(self._keys):
            self._index.setdefault(key.lower() if key.isascii() else key, index)

    def __getitem__(self, key: str | int | slice) -> Any:
        if isinstance(key, str):
            try:
                index = self._index[key.lower() if key.isascii() else key]
            except KeyError:
                raise IndexError("No item with that key") from None
            return self._values[index]
        return self._values[key]

    def __iter__(self):
        return iter(self._values)

    def __len__(self) -> int:
        return len(self._values)

    def keys(self) -> list[str]:
        return list(self._keys)

    def __repr__(self) -> str:
        return f"Row({dict(zip(self._keys, self._values))!r})"

    def __eq__(self, other: object) -> bool:
        if isinstance(other, Row):
            return self._values == other._values
        if isinstance(other, (tuple, list)):
            return self._values == tuple(other)
        return NotImplemented

    def __hash__(self) -> int:
        return hash(self._values)


class _CursorContext(Coroutine):
    def __init__(self, coroutine):
        self._coroutine = coroutine

    def send(self, value):
        return self._coroutine.send(value)

    def throw(self, *args):
        return self._coroutine.throw(*args)

    def close(self):
        return self._coroutine.close()

    def __await__(self):
        return self._coroutine.__await__()

    async def __aenter__(self):
        self._cursor = await self
        return self._cursor

    async def __aexit__(self, exc_type, exc_val, exc_tb):
        return await self._cursor.__aexit__(exc_type, exc_val, exc_tb)


def _cursor_context(method):
    @wraps(method)
    def wrapped(*args, **kwargs):
        return _CursorContext(method(*args, **kwargs))

    return wrapped


class _SqlResult:
    __slots__ = ("columns", "rows", "changes", "lastrowid", "rowcount")

    def __init__(self, columns, rows, changes, lastrowid, rowcount):
        self.columns = tuple(columns)
        self.rows = list(rows)
        self.changes = int(changes)
        self.lastrowid = lastrowid
        self.rowcount = -1 if rowcount is None else rowcount


def _validate_row_factory(factory):
    if factory is not None and factory is not sqlite3.Row and not callable(factory):
        raise TypeError("row_factory must be None, sqlite3.Row or a callable")
    return factory


class AsyncBeaverConnection:
    """A local, engine-owned connection view with an aiosqlite-shaped API."""

    def __init__(self, db) -> None:
        self._db = db
        self._generation = db._generation
        self._closed = False
        self._cursors = WeakSet()
        self._operations = set()
        self._retired = set()
        self._row_factory: Callable | type | None = sqlite3.Row

    def _ensure_open(self) -> None:
        if self._closed:
            raise SessionClosedError("the raw connection view is closed")
        if self._db._generation != self._generation:
            raise SessionClosedError("database closed during a raw connection call")
        # Raises SessionClosedError before the database is connected.
        self._db._connected()

    def _target(self):
        self._ensure_open()
        db = self._db
        native = db._connected()
        scope = db._scopes.get(asyncio.current_task())
        return scope.tx if scope is not None else native

    async def _run(self, operation):
        self._operations.add(operation)
        try:
            return await operation
        finally:
            self._operations.discard(operation)

    @_cursor_context
    async def execute(self, sql: str, parameters: Any = None) -> "AsyncBeaverCursor":
        cursor = await self.cursor()
        return await cursor.execute(sql, parameters)

    @_cursor_context
    async def executemany(
        self, sql: str, parameters: Iterable[Any]
    ) -> "AsyncBeaverCursor":
        cursor = await self.cursor()
        return await cursor.executemany(sql, parameters)

    @_cursor_context
    async def executescript(self, sql_script: str) -> "AsyncBeaverCursor":
        cursor = await self.cursor()
        return await cursor.executescript(sql_script)

    @_cursor_context
    async def cursor(self) -> "AsyncBeaverCursor":
        self._ensure_open()
        cursor = AsyncBeaverCursor(self)
        self._cursors.add(cursor)
        return cursor

    async def commit(self) -> None:
        """No-op outside a transaction; a managed transaction owns its commit."""
        self._ensure_open()
        if self._db._scopes.get(asyncio.current_task()) is not None:
            raise RuntimeError("a raw connection cannot commit a managed transaction")

    async def rollback(self) -> None:
        """No-op outside a transaction; a managed transaction owns its rollback."""
        self._ensure_open()
        if self._db._scopes.get(asyncio.current_task()) is not None:
            raise RuntimeError(
                "a raw connection cannot roll back a managed transaction"
            )

    async def close(self) -> None:
        """Retire this view. The database still owns the underlying connection."""
        self._closed = True
        for operation in tuple(self._operations):
            operation.cancel()
        results = await asyncio.gather(
            *(cursor.close() for cursor in self._cursors),
            *self._retired,
            return_exceptions=True,
        )
        for result in results:
            if isinstance(result, BaseException):
                raise result

    async def __aenter__(self) -> "AsyncBeaverConnection":
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb) -> None:
        await self.close()

    @property
    def row_factory(self):
        return self._row_factory

    @row_factory.setter
    def row_factory(self, factory) -> None:
        self._row_factory = _validate_row_factory(factory)


class AsyncBeaverCursor:
    """An aiosqlite-shaped cursor on an incremental SQLite statement."""

    def __init__(self, connection: AsyncBeaverConnection) -> None:
        self._connection = connection
        self._native = None
        self._scope = None
        self._pending = None
        self._operation_lock = asyncio.Lock()
        self._columns: tuple[str, ...] = ()
        self._description: tuple | None = None
        self._rowcount = -1
        self._lastrowid: int | None = None
        self._closed = False
        self._arraysize = 1
        self._row_factory = connection.row_factory

    def __del__(self):
        if self._native is None:
            return
        try:
            asyncio.get_running_loop()
        except RuntimeError:
            return
        cleanup = self._native.close()
        retired = self._connection._retired
        retired.add(cleanup)
        cleanup.add_done_callback(retired.discard)

    def _adopt(self, result: _SqlResult) -> None:
        self._columns = result.columns
        self._description = (
            tuple((name, None, None, None, None, None, None) for name in self._columns)
            if self._columns
            else None
        )
        self._rowcount = result.rowcount

    def _ensure_open(self) -> None:
        self._connection._ensure_open()
        if self._closed:
            raise sqlite3.ProgrammingError("Cannot operate on a closed cursor")

    def _convert(self, row: tuple[Any, ...]):
        factory = self._row_factory
        if factory is None:
            return tuple(row)
        if factory is sqlite3.Row or factory is Row:
            return Row(self._columns, row)
        return factory(self, tuple(row))

    async def _reset(self):
        native, self._native = self._native, None
        if self._scope is not None:
            self._scope.sql_cursors.discard(self)
            self._scope = None
        if native is not None:
            await native.close()

    async def _execute(self, method, *args):
        async with self._operation_lock:
            self._ensure_open()
            await self._reset()
            target = self._connection._target()
            self._pending = getattr(target, method)(*args)
            try:
                result = await self._connection._run(self._pending)
            finally:
                self._pending = None
            if method == "sql_cursor":
                self._native, result = result
                self._scope = self._connection._db._scopes.get(asyncio.current_task())
                if self._scope is not None:
                    self._scope.sql_cursors.add(self)
            if self._closed:
                await self._reset()
                self._ensure_open()
            result = _SqlResult(*result)
            self._adopt(result)
            if not self._columns:
                await self._reset()
            if method == "sql_cursor":
                self._lastrowid = result.lastrowid
            return self

    async def execute(self, sql: str, parameters: Any = None) -> "AsyncBeaverCursor":
        return await self._execute("sql_cursor", sql, parameters)

    async def executemany(
        self, sql: str, parameters: Iterable[Any]
    ) -> "AsyncBeaverCursor":
        return await self._execute("sql_executemany", sql, parameters)

    async def executescript(self, sql_script: str) -> "AsyncBeaverCursor":
        await self._execute("sql_executescript", sql_script)
        self._rowcount = -1
        return self

    async def _fetch(self, size):
        async with self._operation_lock:
            self._ensure_open()
            active = self._connection._db._scopes.get(asyncio.current_task())
            current = active
            while current is not None and current is not self._scope:
                current = current.parent
            if self._native is not None and (
                current is not self._scope
                or (active is not None and self._scope is None)
            ):
                raise SessionClosedError(
                    "cursor must be fetched in its owning transaction"
                )
            rows = []
            while self._native is not None and size != 0:
                batch_size = 64 if size < 0 else min(size, 64)
                try:
                    result = _SqlResult(
                        *await self._connection._run(self._native.fetch(batch_size))
                    )
                except asyncio.CancelledError:
                    try:
                        await self.close()
                    except Exception:
                        pass
                    raise
                self._ensure_open()
                self._rowcount = result.rowcount
                rows.extend(self._convert(row) for row in result.rows)
                if len(result.rows) < batch_size:
                    break
                if size > 0:
                    size -= len(result.rows)
            return rows

    async def fetchone(self):
        rows = await self._fetch(1)
        return rows[0] if rows else None

    async def fetchmany(self, size: int | None = None):
        size = self._arraysize if size is None else size
        return await self._fetch(size or -1)

    async def fetchall(self):
        return await self._fetch(-1)

    async def close(self) -> None:
        self._closed = True
        if self._pending is not None:
            self._pending.cancel()
        await self._reset()

    def __aiter__(self) -> AsyncIterator[Any]:
        return self

    async def __anext__(self):
        rows = await self._fetch(1)
        if not rows:
            raise StopAsyncIteration
        return rows[0]

    async def __aenter__(self) -> "AsyncBeaverCursor":
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb) -> None:
        try:
            await self.close()
        except Exception as error:
            if exc_val is None:
                raise
            exc_val.add_note(f"SQL cursor close also failed: {error}")

    @property
    def connection(self) -> AsyncBeaverConnection:
        return self._connection

    @property
    def rowcount(self) -> int:
        return self._rowcount

    @property
    def lastrowid(self) -> int | None:
        return self._lastrowid

    @property
    def description(self) -> tuple | None:
        return self._description

    @property
    def arraysize(self) -> int:
        return self._arraysize

    @arraysize.setter
    def arraysize(self, value: int) -> None:
        if not isinstance(value, int) or value < 0:
            raise ValueError("arraysize must be a non-negative integer")
        self._arraysize = value

    @property
    def row_factory(self):
        return self._row_factory

    @row_factory.setter
    def row_factory(self, factory) -> None:
        self._row_factory = _validate_row_factory(factory)
