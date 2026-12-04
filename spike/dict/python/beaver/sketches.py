"""Approximate sets backed by the native engine.

A sketch answers two questions about a stream of items with a fixed size: the
filter says whether one was ever added, and the registers say about how many
distinct ones there were. Both live in one blob in the file.

An item is hashed as the bytes it is. A sketch created ``raw`` takes ``str`` and
``bytes``; one created ``json`` takes anything and hashes canonical JSON with
sorted keys, which is how a model or a dict becomes stable. A read-only 2.5
archive reports ``legacy_json``: its items are the JSON text 2.5 produced, and
the caller supplies those bytes.
"""

from __future__ import annotations

import asyncio
import json
from typing import TYPE_CHECKING, Iterable

if TYPE_CHECKING:
    from . import AsyncBeaverDB


def _canonical(value) -> bytes:
    return json.dumps(value, sort_keys=True, separators=(",", ":")).encode("utf-8")


def _stats(pairs) -> dict:
    raw = dict(pairs)
    for key in ("exists", "saturated"):
        raw[key] = bool(raw.get(key, 0))
    for key in (
        "bytes",
        "pending",
        "revision",
        "capacity",
        "bits",
        "probes",
        "registers",
        "estimate",
    ):
        raw[key] = int(raw[key])
    for key in ("precision", "encoding"):
        raw[key] = int(raw[key])
    encoding = {1: "raw", 2: "json", 3: "legacy_json"}.get(raw.pop("encoding"), "raw")
    return {
        "exists": raw.pop("exists"),
        "bytes": raw.pop("bytes"),
        "pending": raw.pop("pending"),
        "revision": raw.pop("revision"),
        "saturated": raw.pop("saturated"),
        "capacity": raw.pop("capacity"),
        "encoding": encoding,
        "bloom": {
            "bits": raw.pop("bits"),
            "k": raw.pop("probes"),
            "fill": raw.pop("fill"),
            "fp_at_capacity": raw.pop("false_positive_rate"),
            "membership_error": raw.pop("membership_error"),
        },
        "hll": {
            "p": raw.pop("precision"),
            "m": raw.pop("registers"),
            "error": raw.pop("count_error"),
            "estimate": raw.pop("estimate"),
        },
    }


from .events import _EventsMixin
from .lifecycle import _locked_mutation, _mutation_lock


class AsyncSketchBatch:
    """Buffer adds and send them in one ``add_many`` call on exit."""

    def __init__(self, manager: "AsyncBeaverSketch"):
        self._manager = manager
        self._pending: list[bytes] = []

    def add(self, item) -> None:
        self._pending.append(self._manager._encode(item))

    def __len__(self) -> int:
        return len(self._pending)

    async def __aenter__(self) -> "AsyncSketchBatch":
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb) -> None:
        if exc_type is not None or not self._pending:
            return
        pending, self._pending = self._pending, []
        async with _mutation_lock(self._manager):
            await self._manager.add_many(pending)


class AsyncBeaverSketch(_EventsMixin):
    """One approximate set: a filter, registers, or both.

    `error_rate` is the 2.5 alias for naming both dials at once.
    """

    def __init__(
        self,
        name: str,
        db: "AsyncBeaverDB",
        *,
        capacity: int | None = None,
        membership: float | None = None,
        count: float | None = None,
        error_rate: float | None = None,
        encoding: str = "raw",
        flush_every: int | None = None,
    ):
        if not isinstance(name, str):
            raise TypeError("name must be a string")
        if not name:
            raise ValueError("sketch name must be nonempty")
        if encoding not in ("raw", "json"):
            raise ValueError(f"unknown sketch encoding {encoding!r}: use raw or json")
        if error_rate is not None:
            if membership is not None or count is not None:
                raise ValueError(
                    "pass either error_rate or membership and count, not both"
                )
            membership = count = error_rate
        self._name = name
        self._db = db
        self.encoding = encoding
        self._options = dict(
            capacity=capacity,
            membership=membership,
            count=count,
            encoding=encoding,
            flush_every=flush_every,
        )
        self._init_lifecycle()

    @property
    def name(self) -> str:
        return self._name

    def _handle(self):
        native = self._db._connected()
        self._db._used_sketches = True
        scope = self._db._scopes.get(asyncio.current_task())
        return (native if scope is None else scope.tx).sketch(
            self._name, **self._options
        )

    def _encode(self, item) -> bytes:
        if isinstance(item, bytes):
            return item
        if isinstance(item, str):
            return item.encode("utf-8")
        if hasattr(item, "model_dump"):
            item = item.model_dump()
        if self.encoding == "json":
            return _canonical(item)
        raise TypeError(
            f"sketch {self.name!r} hashes raw bytes; create it with encoding='json' "
            f"to add {type(item).__name__}"
        )

    async def _add(self, write, items) -> None:
        finished = asyncio.get_running_loop().create_future()
        active = self._db._sketch_adds
        active.add(finished)
        try:
            await write(items)
        finally:
            active.remove(finished)
            finished.set_result(None)

    @_locked_mutation
    async def add(self, item) -> None:
        await self._add(self._handle().add, self._encode(item))

    async def add_many(self, items: Iterable) -> None:
        await self._add(self._handle().add_many, [self._encode(item) for item in items])

    def batched(self) -> "AsyncSketchBatch":
        """Buffer adds and flush them in one call on exit."""
        return AsyncSketchBatch(self)

    async def contains(self, item, *, cached: bool = False) -> bool:
        return await self._handle().contains(self._encode(item), cached=cached)

    async def contains_many(
        self, items: Iterable, *, cached: bool = False
    ) -> list[bool]:
        return await self._handle().contains_many(
            [self._encode(item) for item in items], cached=cached
        )

    async def count(self) -> int:
        return await self._handle().count()

    async def stats(self) -> dict:
        return _stats(await self._handle().stats())

    async def merge(self, other: "AsyncBeaverSketch") -> None:
        other._same_database(self._db)
        await self._handle().merge(other._handle())

    async def flush(self) -> None:
        await self._handle().flush()

    async def clear(self) -> None:
        await self._handle().clear()

    async def to_bytes(self) -> bytes:
        return await self._handle().to_bytes()

    def _same_database(self, db) -> None:
        if self._db is not db:
            raise ValueError("two sketches from different databases cannot be merged")
