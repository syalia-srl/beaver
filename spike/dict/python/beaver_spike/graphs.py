"""Directed graphs backed by the native Beaver engine.

One collection stores rows keyed by source, target and label. Metadata is JSON
in the released `__beaver_edges__` column; a model passed to `graph()` validates
it on read. Traversal yields ids in primary-key order, as the 2.5 query did.
"""

from __future__ import annotations

import asyncio
import json
from typing import TYPE_CHECKING, AsyncIterator

from pydantic import BaseModel

if TYPE_CHECKING:
    from . import AsyncBeaverDB
from .events import _EventsMixin
from .lifecycle import _locked_mutation


class Edge[T](BaseModel):
    """One directed edge and its optional metadata."""

    source: str
    target: str
    label: str
    metadata: T | None = None


class AsyncBeaverGraph[T: BaseModel](_EventsMixin):
    """A collection of directed edges between string ids."""

    def __init__(
        self,
        name: str,
        db: "AsyncBeaverDB",
        model: type[T] | None = None,
    ):
        if not isinstance(name, str) or not name:
            raise TypeError("Graph name must be a non-empty string.")
        self._name = name
        self._db = db
        self._model = model
        self._edge_model = Edge[model] if model else Edge
        self._init_lifecycle()

    @property
    def name(self) -> str:
        return self._name

    def _handle(self):
        native = self._db._connected()
        scope = self._db._scopes.get(asyncio.current_task())
        return (native if scope is None else scope.tx).graph(self._name)

    def _serialize(self, value):
        # 2.5 treated a falsy metadata value as absent, so an empty object and
        # None both became a NULL column.
        if not value:
            return None
        if isinstance(value, BaseModel):
            return value.model_dump_json()
        return json.dumps(value, allow_nan=False)

    def _deserialize(self, raw):
        if raw is None:
            return None
        if self._model is not None:
            return self._model.model_validate_json(raw)
        return json.loads(raw)

    @_locked_mutation
    async def link(
        self, source: str, target: str, label: str, metadata: T | None = None
    ) -> None:
        """Create or replace one directed edge."""
        await self._handle().link(source, target, label, self._serialize(metadata))

    @_locked_mutation
    async def unlink(self, source: str, target: str, label: str) -> None:
        """Remove one edge; a missing edge is a no-op."""
        await self._handle().unlink(source, target, label)

    async def linked(self, source: str, target: str, label: str) -> bool:
        """Whether the exact edge exists."""
        return await self._handle().linked(source, target, label)

    async def get(self, source: str, target: str, label: str) -> Edge[T]:
        """One edge with metadata. Raises ``KeyError`` when it is missing."""
        source_, target_, label_, raw = await self._handle().get(source, target, label)
        edge = self._edge_model(
            source=source_,
            target=target_,
            label=label_,
            metadata=self._deserialize(raw),
        )
        return edge

    async def children(
        self, source: str, label: str | None = None
    ) -> AsyncIterator[str]:
        """Target ids reachable from ``source``, in primary-key order."""
        for target in await self._handle().children(source, label or None):
            yield target

    async def parents(
        self, target: str, label: str | None = None
    ) -> AsyncIterator[str]:
        """Source ids that reach ``target``, in primary-key order."""
        for source in await self._handle().parents(target, label or None):
            yield source

    async def edges(
        self, source: str, label: str | None = None
    ) -> AsyncIterator[Edge[T]]:
        """Full outgoing edges, in primary-key order."""
        rows = await self._handle().edges(source, label or None)
        for target, edge_label, raw in rows:
            yield self._edge_model(
                source=source,
                target=target,
                label=edge_label,
                metadata=self._deserialize(raw),
            )

    async def count(self) -> int:
        """Every edge in this collection."""
        return await self._handle().count()

    @_locked_mutation
    async def clear(self) -> None:
        """Remove every edge in this collection."""
        await self._handle().clear()
