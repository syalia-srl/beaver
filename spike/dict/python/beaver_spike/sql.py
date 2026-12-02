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
from collections.abc import AsyncIterator, Callable, Iterable, Sequence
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
        self._index = {key: index for index, key in enumerate(self._keys)}

    def __getitem__(self, key: str | int | slice) -> Any:
        if isinstance(key, str):
            return self._values[self._index[key]]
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


class _SqlResult:
    __slots__ = ("columns", "rows", "changes", "lastrowid")

    def __init__(self, columns, rows, changes, lastrowid):
        self.columns = tuple(columns)
        self.rows = list(rows)
        self.changes = int(changes)
        self.lastrowid = lastrowid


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

    async def _execute(self, sql: str, parameters: Any = None) -> _SqlResult:
        columns, rows, changes, lastrowid = await self._target().sql_execute(
            sql, parameters
        )
        return _SqlResult(columns, rows, changes, lastrowid)

    async def _executemany(self, sql: str, parameters: Iterable[Any]) -> _SqlResult:
        columns, rows, changes, lastrowid = await self._target().sql_executemany(
            sql, parameters
        )
        return _SqlResult(columns, rows, changes, lastrowid)

    async def _executescript(self, sql_script: str) -> _SqlResult:
        columns, rows, changes, lastrowid = await self._target().sql_executescript(
            sql_script
        )
        return _SqlResult(columns, rows, changes, lastrowid)

    async def execute(self, sql: str, parameters: Any = None) -> "AsyncBeaverCursor":
        return AsyncBeaverCursor(self, await self._execute(sql, parameters))

    async def executemany(
        self, sql: str, parameters: Iterable[Any]
    ) -> "AsyncBeaverCursor":
        return AsyncBeaverCursor(self, await self._executemany(sql, parameters))

    async def executescript(self, sql_script: str) -> "AsyncBeaverCursor":
        return AsyncBeaverCursor(self, await self._executescript(sql_script))

    async def cursor(self) -> "AsyncBeaverCursor":
        self._ensure_open()
        return AsyncBeaverCursor(self, None)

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
    """An aiosqlite-shaped cursor over materialized rows from the Rust engine."""

    def __init__(
        self,
        connection: AsyncBeaverConnection,
        result: _SqlResult | None = None,
    ) -> None:
        self._connection = connection
        self._rows: list[tuple[Any, ...]] = []
        self._columns: tuple[str, ...] = ()
        self._description: tuple | None = None
        self._position = 0
        self._rowcount = -1
        self._lastrowid: int | None = None
        self._closed = False
        self._arraysize = 1
        self._row_factory = connection.row_factory
        if result is not None:
            self._adopt(result)

    def _adopt(self, result: _SqlResult) -> None:
        self._columns = result.columns
        self._rows = [tuple(row) for row in result.rows]
        self._description = (
            tuple((name, None, None, None, None, None, None) for name in self._columns)
            if self._columns
            else None
        )
        self._position = 0
        self._rowcount = -1 if self._columns else result.changes
        self._lastrowid = None if self._columns else result.lastrowid

    def _ensure_open(self) -> None:
        if self._closed:
            raise sqlite3.ProgrammingError("Cannot operate on a closed cursor")
        self._connection._ensure_open()

    def _convert(self, row: tuple[Any, ...]):
        factory = self._row_factory
        if factory is None:
            return tuple(row)
        if factory is sqlite3.Row or factory is Row:
            return Row(self._columns, row)
        return factory(self, tuple(row))

    async def execute(self, sql: str, parameters: Any = None) -> "AsyncBeaverCursor":
        self._ensure_open()
        self._adopt(await self._connection._execute(sql, parameters))
        return self

    async def executemany(
        self, sql: str, parameters: Iterable[Any]
    ) -> "AsyncBeaverCursor":
        self._ensure_open()
        self._adopt(await self._connection._executemany(sql, parameters))
        return self

    async def executescript(self, sql_script: str) -> "AsyncBeaverCursor":
        self._ensure_open()
        self._adopt(await self._connection._executescript(sql_script))
        return self

    async def fetchone(self):
        self._ensure_open()
        if self._position >= len(self._rows):
            return None
        row = self._rows[self._position]
        self._position += 1
        return self._convert(row)

    async def fetchmany(self, size: int | None = None):
        self._ensure_open()
        if size is None:
            size = self._arraysize
        if size < 0:
            size = len(self._rows) - self._position
        start = self._position
        self._position = min(start + size, len(self._rows))
        return [self._convert(row) for row in self._rows[start : self._position]]

    async def fetchall(self):
        self._ensure_open()
        rows = [self._convert(row) for row in self._rows[self._position :]]
        self._position = len(self._rows)
        return rows

    async def close(self) -> None:
        self._closed = True
        self._rows.clear()
        self._position = 0

    def __aiter__(self) -> AsyncIterator[Any]:
        return self

    async def __anext__(self):
        row = await self.fetchone()
        if row is None:
            raise StopAsyncIteration
        return row

    async def __aenter__(self) -> "AsyncBeaverCursor":
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb) -> None:
        await self.close()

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
