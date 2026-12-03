"""Time logs backed by the native Beaver engine."""

from __future__ import annotations

import asyncio
import json
import shutil
from tempfile import TemporaryFile
from typing import IO, AsyncIterator, NamedTuple

from pydantic import BaseModel

from .queries import Filter

__all__ = [
    "AsyncBeaverLog",
    "AsyncLogBatch",
    "FieldIndex",
    "LogEntry",
    "QueryPlan",
]
from .events import _EventsMixin
from .lifecycle import _locked_mutation, _mutation_lock


class LogEntry[T](NamedTuple):
    timestamp: float
    data: T


class FieldIndex(NamedTuple):
    field: str
    declared: bool
    complete: bool
    rows: int


class QueryPlan(NamedTuple):
    indexed: list[str]
    scanned: list[str]
    estimated_rows: int


def _validate_format(format):
    if format not in ("json", "jsonl"):
        raise ValueError("format must be 'json' or 'jsonl'")


def _validate_strategy(strategy):
    if strategy not in ("append", "overwrite"):
        raise ValueError("strategy must be 'append' or 'overwrite'")


def _compile(where):
    if where is None:
        return []
    if isinstance(where, Filter):
        where = [where]
    return [
        (filter.path, filter.operator, json.dumps(filter.value)) for filter in where
    ]


def _read_records(fp, format):
    if format == "json":
        document = json.load(fp)
        if not isinstance(document, dict):
            raise ValueError("log dump must be an object")
        records = document.get("items", [])
        if not isinstance(records, list):
            raise ValueError("log dump requires an items array")
        return records
    return [json.loads(line) for line in fp if line.strip()]


def _entry(record):
    if not isinstance(record, dict) or "data" not in record:
        raise ValueError("log entry requires data")
    return record.get("timestamp"), record["data"]


class AsyncBeaverLog[T: BaseModel](_EventsMixin):
    """An append-only time-indexed log with a host JSON codec."""

    def __init__(
        self,
        name: str,
        db,
        model: type[T] | None = None,
        indexed: list[str] | None = None,
    ):
        if not isinstance(name, str):
            raise TypeError("name must be a string")
        if not name:
            raise ValueError("log name must be nonempty")
        if indexed is not None and (
            not isinstance(indexed, (list, tuple))
            or not all(isinstance(field, str) for field in indexed)
        ):
            raise TypeError("indexed must be a list of strings")
        self._name = name
        self._db = db
        self._model = model
        self._indexed: list[str] = list(indexed or [])
        self._init_lifecycle()

    def _handle(self):
        native = self._db._connected()
        scope = self._db._scopes.get(asyncio.current_task())
        owner = native if scope is None else scope.tx
        return owner.log(self._name, self._indexed or None)

    def _serialize(self, value):
        raw = (
            value.model_dump_json()
            if isinstance(value, BaseModel)
            else json.dumps(value)
        )
        if self._model is None:
            return raw
        return self._model.model_validate_json(raw).model_dump_json()

    def _deserialize(self, raw):
        if self._model is not None:
            return self._model.model_validate_json(raw)
        return json.loads(raw)

    @_locked_mutation
    async def log(self, data: T, timestamp: float | None = None) -> None:
        """Append one entry. A missing or zero timestamp means now."""
        await self._handle().append_raw(self._serialize(data), timestamp)

    async def range(
        self,
        start: float | None = None,
        end: float | None = None,
        limit: int | None = None,
        where: list[Filter] | None = None,
        order: str = "ASC",
        offset: int | None = None,
    ) -> list[LogEntry[T]]:
        """Return entries within inclusive bounds."""
        rows = await self._handle().range_raw(
            start, end, limit, offset, order, _compile(where)
        )
        return [LogEntry(timestamp, self._deserialize(raw)) for timestamp, raw in rows]

    async def indexes(self) -> list[FieldIndex]:
        """The declared fields, whether each is trusted, and its row count."""
        return [FieldIndex(*row) for row in await self._handle().indexes()]

    async def explain(self, where: list[Filter]) -> QueryPlan:
        """Which filters resolve by index and which fall back to a scan."""
        plan = await self._handle().explain(_compile(where))
        return QueryPlan(*plan)

    async def reindex(self, fields: list[str] | None = None) -> int:
        """Backfill the field index for this log and mark those fields complete."""
        return await self._handle().reindex(fields)

    async def count(self) -> int:
        """Return the total number of entries."""
        return await self._handle().count()

    @_locked_mutation
    async def clear(self) -> None:
        """Remove every entry and index row in this log."""
        await self._handle().clear()

    async def live(self, poll_interval: float = 0.1) -> AsyncIterator[LogEntry[T]]:
        """Yield entries committed after the first poll, forever."""
        cursor = self._handle().live(poll_interval)
        try:
            while True:
                item = await cursor.next_decoded(self._deserialize)
                if item is None:
                    return
                yield LogEntry(*item)
        finally:
            cursor.cancel()

    async def _iter_dump_items(self):
        for timestamp, raw in await self._handle().range_raw(
            None, None, None, None, "ASC", []
        ):
            data = self._deserialize(raw)
            if self._model is not None:
                data = json.loads(data.model_dump_json())
            yield {"timestamp": timestamp, "data": data}

    async def dump(
        self, fp: IO[str] | None = None, format: str = "json", indent: int = 2
    ) -> dict | None:
        """Serialize the log in the released metadata and item shape."""
        _validate_format(format)
        if format == "jsonl" and fp is None:
            raise ValueError("JSONL format requires fp.")
        items = [item async for item in self._iter_dump_items()]
        if format == "json":
            document = {
                "metadata": {"type": "Log", "name": self._name, "count": len(items)},
                "items": items,
            }
            if fp is None:
                return document
            with TemporaryFile("w+", encoding="utf-8") as staged:
                json.dump(document, staged, indent=indent)
                staged.seek(0)
                shutil.copyfileobj(staged, fp)
            return None
        with TemporaryFile("w+", encoding="utf-8") as staged:
            for item in items:
                staged.write(json.dumps(item) + "\n")
            staged.seek(0)
            shutil.copyfileobj(staged, fp)
        return None

    async def load(
        self, fp: IO[str], format: str = "json", strategy: str = "overwrite"
    ) -> None:
        """Load a dump atomically, preserving supplied timestamps and payloads."""
        _validate_format(format)
        _validate_strategy(strategy)
        records = await asyncio.to_thread(_read_records, fp, format)
        entries = []
        for record in records:
            timestamp, data = _entry(record)
            entries.append((self._serialize(data), timestamp))
        await self._handle().load_raw(strategy, entries)

    def batched(self) -> AsyncLogBatch[T]:
        """Return an async context manager for buffered bulk appends."""
        return AsyncLogBatch(self)


class AsyncLogBatch[T: BaseModel]:
    """Buffer appends and flush them as one atomic, monotonic batch."""

    def __init__(self, manager: AsyncBeaverLog[T]):
        self._manager = manager
        self._entries: list[tuple[str, float | None]] = []

    def log(self, data: T, timestamp: float | None = None) -> None:
        self._entries.append((self._manager._serialize(data), timestamp))

    async def __aenter__(self):
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb):
        entries, self._entries = self._entries, []
        if exc_type is None and entries:
            async with _mutation_lock(self._manager):
                await self._manager._handle().append_batch_raw(entries)
