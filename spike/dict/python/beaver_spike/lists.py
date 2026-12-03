"""Ordered lists backed by the native Beaver engine."""

from __future__ import annotations

import asyncio
import json
import operator
import os
import shutil
from datetime import datetime, timezone
from pathlib import Path
from tempfile import NamedTemporaryFile, TemporaryDirectory, TemporaryFile
from typing import IO, TYPE_CHECKING

from pydantic import BaseModel

from ._native import validate_list_json
from ._streams import _ImportReader

if TYPE_CHECKING:
    from . import AsyncBeaverDB


def _index(value):
    index = operator.index(value)
    # Values outside SQLite's signed integer range cannot address a row. The
    # engine still gets to apply its normal index errors and insertion clipping.
    return max(-(2**63), min(2**63 - 1, index))


from .events import _EventsMixin
from .lifecycle import _locked_mutation, _mutation_lock


class AsyncBeaverList[T: BaseModel](_EventsMixin):
    def __init__(self, name: str, db: AsyncBeaverDB, model: type[T] | None):
        if not isinstance(name, str):
            raise TypeError("name must be a string")
        self._name = name
        self._db = db
        self._model = model
        self._init_lifecycle()

    def _handle(self):
        native = self._db._connected()
        scope = self._db._scopes.get(asyncio.current_task())
        return (native if scope is None else scope.tx).list(self._name)

    def _serialize(self, value):
        raw = (
            value.model_dump_json()
            if isinstance(value, BaseModel)
            else json.dumps(value, allow_nan=False)
        )
        if self._model is None:
            return raw
        validate_list_json(raw)
        return self._normalize(raw)

    def _normalize(self, raw):
        return self._model.model_validate_json(raw).model_dump_json()

    def _deserialize(self, raw):
        return (
            json.loads(raw)
            if self._model is None
            else self._model.model_validate_json(raw)
        )

    async def count(self) -> int:
        return await self._handle().count()

    async def get(self, index: int | slice) -> T | list[T]:
        handle = self._handle()
        if isinstance(index, slice):
            start = None if index.start is None else _index(index.start)
            stop = None if index.stop is None else _index(index.stop)
            step = 1 if index.step is None else _index(index.step)
            rows = await handle.get_slice(start, stop, step)
            return [self._deserialize(raw) for raw in rows]
        return self._deserialize(await handle.get(_index(index)))

    @_locked_mutation
    async def set(self, index: int, value: T) -> None:
        await self._handle().set(_index(index), self._serialize(value))

    @_locked_mutation
    async def delete(self, index: int) -> None:
        await self._handle().delete(_index(index))

    @_locked_mutation
    async def push(self, value: T) -> None:
        await self._handle().push(self._serialize(value))

    @_locked_mutation
    async def prepend(self, value: T) -> None:
        await self._handle().prepend(self._serialize(value))

    @_locked_mutation
    async def insert(self, index: int, value: T) -> None:
        await self._handle().insert(_index(index), self._serialize(value))

    async def contains(self, value: T) -> bool:
        return await self._handle().contains(self._serialize(value))

    @_locked_mutation
    async def clear(self) -> None:
        await self._handle().clear()

    async def _remove(self, tail):
        if self._model is None:
            handle = self._handle()
            raw = await (handle.pop() if tail else handle.deque())
            return None if raw is None else self._deserialize(raw)
        # Check the model before deleting while holding the same transaction.
        # This also preserves the row if an outer user catches ValidationError.
        async with self._db.transaction():
            handle = self._handle()
            index = -1 if tail else 0
            try:
                raw = await handle.get(index)
            except IndexError:
                return None
            value = self._deserialize(raw)
            await handle.delete(index)
            return value

    @_locked_mutation
    async def pop(self) -> T | None:
        return await self._remove(True)

    @_locked_mutation
    async def deque(self) -> T | None:
        return await self._remove(False)

    async def __aiter__(self):
        for raw in await self._handle().snapshot():
            yield self._deserialize(raw)

    def batched(self) -> AsyncListBatch[T]:
        return AsyncListBatch(self)

    async def dump(
        self, fp: IO[str] | None = None, format: str = "json", indent: int = 2
    ) -> dict | None:
        if format == "jsonl" and fp is None:
            raise ValueError("JSONL format requires fp.")
        handle = self._handle()
        with TemporaryDirectory() as directory:
            path = Path(directory) / "snapshot"
            native_format = (
                "jsonl" if self._model is not None and format == "json" else format
            )
            await handle.dump_file(native_format, path)
            with path.open(encoding="utf-8") as source:
                if format == "json":
                    if self._model is None:
                        result = json.load(source)
                    else:
                        items = [json.loads(self._normalize(line)) for line in source]
                        result = {
                            "metadata": {
                                "type": "List",
                                "name": self._name,
                                "count": len(items),
                                "dump_date": datetime.now(timezone.utc).isoformat(),
                            },
                            "items": items,
                        }
                    if fp is None:
                        return result
                    fp.write(json.dumps(result, indent=indent, allow_nan=False))
                elif self._model is None:
                    shutil.copyfileobj(source, fp)
                else:
                    with TemporaryFile("w+", encoding="utf-8") as staged:
                        for line in source:
                            staged.write(self._normalize(line) + "\n")
                        staged.seek(0)
                        shutil.copyfileobj(staged, fp)

    async def dump_file(self, path: str | os.PathLike, format: str = "json") -> None:
        """Atomically publish a complete dump to a filesystem path."""
        if self._model is None:
            await self._handle().dump_file(format, path)
            return
        with NamedTemporaryFile(
            "w", encoding="utf-8", dir=Path(path).parent, delete=False
        ) as staged:
            temporary = Path(staged.name)
            try:
                await self.dump(staged, format)
                staged.close()
                temporary.replace(path)
            finally:
                temporary.unlink(missing_ok=True)

    async def load(
        self, fp: IO[str], format: str = "json", strategy: str = "overwrite"
    ) -> None:
        reader = _ImportReader(fp)
        normalize = None if self._model is None else self._normalize
        try:
            await self._handle().load(format, strategy, reader, normalize)
        except asyncio.CancelledError:
            reader.canceled = True
            raise


class AsyncListBatch[T: BaseModel]:
    def __init__(self, manager: AsyncBeaverList[T]):
        self._manager = manager
        self._pushes = []
        self._prepends = []

    def push(self, value: T) -> None:
        self._pushes.append(value)

    def prepend(self, value: T) -> None:
        self._prepends.append(value)

    async def __aenter__(self):
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb):
        pushes, self._pushes = self._pushes, []
        prepends, self._prepends = self._prepends, []
        if exc_type is None and (pushes or prepends):
            manager = self._manager
            async with _mutation_lock(manager):
                await manager._handle().write_batch(
                    [manager._serialize(value) for value in pushes],
                    [manager._serialize(value) for value in prepends],
                )
