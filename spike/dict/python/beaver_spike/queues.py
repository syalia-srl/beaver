"""Priority queues backed by the native Beaver engine."""

from __future__ import annotations

import asyncio
import json
import os
import shutil
from datetime import datetime, timezone
from pathlib import Path
from tempfile import NamedTemporaryFile, TemporaryFile
from typing import IO, TYPE_CHECKING, NamedTuple

from pydantic import BaseModel

if TYPE_CHECKING:
    from . import AsyncBeaverDB
from .events import _EventsMixin
from .lifecycle import _locked_mutation


class QueueItem[T](NamedTuple):
    """An item ordered by ascending priority, timestamp, then insertion."""

    priority: float
    timestamp: float
    data: T


def _validate_format(format):
    if format not in ("json", "jsonl"):
        raise ValueError("format must be 'json' or 'jsonl'")


def _priority(value):
    # SQLite coerces numeric text and booleans to REAL. Match the released
    # client by doing the same coercion in the host before the write.
    return float(value)


def _read_records(fp, format):
    if format == "json":
        document = json.load(fp)
        if not isinstance(document, dict):
            raise ValueError("queue dump must be an object")
        records = document.get("items", [])
        if not isinstance(records, list):
            raise ValueError("queue dump requires an items array")
        return records
    return [json.loads(line) for line in fp if line.strip()]


def _entry(record):
    if not isinstance(record, dict) or "priority" not in record or "data" not in record:
        raise ValueError("queue entry requires priority and data")
    return _priority(record["priority"]), record["data"]


class AsyncBeaverQueue[T: BaseModel](_EventsMixin):
    """A persistent producer-consumer queue with a host-side JSON codec."""

    def __init__(self, name: str, db: AsyncBeaverDB, model: type[T] | None):
        if not isinstance(name, str):
            raise TypeError("name must be a string")
        if not name:
            raise ValueError("queue name must be nonempty")
        self._name = name
        self._db = db
        self._model = model
        self._init_lifecycle()

    def _handle(self):
        native = self._db._connected()
        scope = self._db._scopes.get(asyncio.current_task())
        return (native if scope is None else scope.tx).queue(self._name)

    def _serialize(self, value):
        if isinstance(value, BaseModel):
            return value.model_dump_json()
        return json.dumps(value)

    def _deserialize(self, raw):
        if self._model is not None:
            return self._model.model_validate_json(raw)
        return json.loads(raw)

    def _plain(self, value):
        if isinstance(value, BaseModel):
            return json.loads(value.model_dump_json())
        return value

    @_locked_mutation
    async def put(self, data: T, priority: float) -> None:
        """Insert data with an ascending numeric priority."""
        await self._handle().put_raw(self._serialize(data), _priority(priority))

    async def peek(self) -> QueueItem[T] | None:
        """Return the next item without removing it."""
        row = await self._handle().peek_raw()
        if row is None:
            return None
        priority, timestamp, raw = row
        return QueueItem(priority, timestamp, self._deserialize(raw))

    async def get(
        self, block: bool = True, timeout: float | None = None
    ) -> QueueItem[T]:
        """Remove and return the next item.

        A nonblocking get raises ``IndexError`` when the queue is empty. A
        blocking get raises ``TimeoutError`` when its deadline expires. Decode
        happens before deletion, so a host decode exception leaves the row.
        """
        handle = self._handle()
        if block:
            timeout = None if timeout is None else float(timeout)
            row = await handle.get_decoded(True, timeout, self._deserialize)
        else:
            row = await handle.get_decoded(False, None, self._deserialize)
        priority, timestamp, data = row
        return QueueItem(priority, timestamp, data)

    async def count(self) -> int:
        """Return the number of stored items."""
        return await self._handle().count()

    async def clear(self) -> None:
        """Remove every item in this queue."""
        await self._handle().clear()

    async def __aiter__(self):
        """Iterate over one ordered snapshot taken before consumption."""
        for priority, timestamp, raw in await self._handle().snapshot_raw():
            yield QueueItem(priority, timestamp, self._deserialize(raw))

    async def dump(
        self, fp: IO[str] | None = None, format: str = "json", indent: int = 2
    ) -> dict | None:
        """Serialize the queue, preserving priority and the JSON codec."""
        _validate_format(format)
        if format == "jsonl" and fp is None:
            raise ValueError("JSONL format requires fp.")
        rows = await self._handle().snapshot_raw()
        items = [
            {
                "priority": priority,
                "timestamp": timestamp,
                "data": self._plain(self._deserialize(raw)),
            }
            for priority, timestamp, raw in rows
        ]
        if format == "json":
            result = {
                "metadata": {
                    "type": "Queue",
                    "name": self._name,
                    "count": len(items),
                    "dump_date": datetime.now(timezone.utc).isoformat(),
                },
                "items": items,
            }
            if fp is None:
                return result
            fp.write(json.dumps(result, indent=indent))
            return None
        # Stage the whole JSONL document so a codec failure publishes nothing.
        with TemporaryFile("w+", encoding="utf-8") as staged:
            for item in items:
                staged.write(json.dumps(item) + "\n")
            staged.seek(0)
            shutil.copyfileobj(staged, fp)
        return None

    async def dump_file(self, path: str | os.PathLike, format: str = "json") -> None:
        """Atomically publish a complete dump to a filesystem path."""
        _validate_format(format)
        destination = Path(path)
        with NamedTemporaryFile(
            "w", encoding="utf-8", dir=destination.parent, delete=False
        ) as staged:
            temporary = Path(staged.name)
            try:
                await self.dump(staged, format)
                staged.close()
                temporary.replace(destination)
            finally:
                temporary.unlink(missing_ok=True)

    async def load(
        self, fp: IO[str], format: str = "json", strategy: str = "overwrite"
    ) -> None:
        """Load a dump atomically, ignoring metadata and imported timestamps."""
        _validate_format(format)
        if strategy not in ("append", "overwrite"):
            raise ValueError("strategy must be 'append' or 'overwrite'")
        # Parse in a worker so a blocked file read releases the event loop and
        # a canceled caller never reaches the writer.
        records = await asyncio.to_thread(_read_records, fp, format)
        items = [
            (_priority(priority), self._serialize(data))
            for priority, data in map(_entry, records)
        ]
        await self._handle().load_raw(strategy, items)
