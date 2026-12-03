"""Vector collections backed by the native Beaver engine.

A collection answers "the k nearest" either by scanning exactly, while its
float32 values fit the exact budget, or from a graph above it. ``near`` takes
the number of neighbours, a recall target the engine measures, or ``exact=True``
to force the scan.
"""

from __future__ import annotations

import asyncio
import json
from typing import TYPE_CHECKING, NamedTuple, Sequence

if TYPE_CHECKING:
    from . import AsyncBeaverDB
from pydantic import BaseModel, SerializeAsAny

from .queries import Filter, _encode_filters
from .events import _EventsMixin
from .lifecycle import _locked_mutation


class VectorItem(BaseModel):
    """Stored id, raw float32 coordinates, metadata, and a zero get score."""

    id: str
    vector: list[float]
    metadata: SerializeAsAny[BaseModel] | dict | None = None
    score: float = 0.0


class VectorHit(NamedTuple):
    """A neighbour with the native distance and the compatibility score."""

    id: str
    distance: float
    metadata: BaseModel | dict | None
    vector: list[float] | None = None
    score: float = 0.0


def _metadata(value):
    if value is None:
        return None
    if isinstance(value, BaseModel):
        return value.model_dump_json()
    return json.dumps(value)


def _stats(pairs) -> dict:
    raw = dict(pairs)
    for key in (
        "exact",
        "saturated",
        "calibrated",
        "stale",
        "legacy_lsh",
        "filter_walk",
    ):
        if key in raw:
            raw[key] = bool(raw[key])
    if raw.get("recall") is not None and raw["recall"] < 0:
        raw["recall"] = None
    return raw


class AsyncBeaverVectors(_EventsMixin):
    """A collection of vectors under one dimension and one metric."""

    def __init__(
        self,
        name: str,
        db: "AsyncBeaverDB",
        model: type[BaseModel] | None = None,
        *,
        dim: int | None = None,
        metric: str | None = None,
        exact_bytes: int | None = None,
    ):
        if not isinstance(name, str):
            raise TypeError("name must be a string")
        if not name:
            raise ValueError("vector collection name must be nonempty")
        if metric is not None and metric not in (
            "euclid",
            "euclidean",
            "l2",
            "cosine",
            "cos",
            "ip",
            "inner",
            "dot",
        ):
            raise ValueError(f"unknown vector metric {metric!r}")
        self._name = name
        self._db = db
        self._model = model
        self._dim = dim
        self._metric = metric
        self._exact_bytes = exact_bytes
        self._init_lifecycle()

    @property
    def name(self) -> str:
        return self._name

    def _handle(self):
        native = self._db._connected()
        scope = self._db._scopes.get(asyncio.current_task())
        return (native if scope is None else scope.tx).vectors(
            self._name, self._dim, self._metric, self._exact_bytes
        )

    def _decode_metadata(self, raw):
        if raw is None:
            return None
        if self._model is not None:
            return self._model.model_validate_json(raw)
        return json.loads(raw)

    @_locked_mutation
    async def set(
        self,
        item_id: str,
        vector: Sequence[float],
        metadata: BaseModel | dict | None = None,
    ) -> None:
        """Store a vector, replacing the item if it exists."""
        await self._handle().set(
            item_id, [float(value) for value in vector], _metadata(metadata)
        )

    async def get(self, item_id: str) -> VectorItem:
        """Return the stored item with its original coordinates and metadata."""
        item_id, vector, metadata, score = await self._handle().get(item_id)
        return VectorItem(
            id=item_id,
            vector=vector,
            metadata=self._decode_metadata(metadata),
            score=score,
        )

    @_locked_mutation
    async def delete(self, item_id: str) -> None:
        await self._handle().delete(item_id)

    async def count(self) -> int:
        return await self._handle().count()

    @_locked_mutation
    async def clear(self) -> None:
        await self._handle().clear()

    async def near(
        self,
        query: Sequence[float],
        k: int = 10,
        candidate_ids: Sequence[str] | None = None,
        filters: Sequence[Filter] | None = None,
        *,
        recall: float | None = None,
        exact: bool = False,
    ) -> tuple[list[VectorHit], dict]:
        """The k nearest vectors, with the stats that say how they were found.

        ``recall`` asks the engine for a measured share of the true top k, which
        needs ``calibrate`` first. ``exact=True`` forces a scan at any size.
        """
        hits, stats = await self._handle().near(
            [float(value) for value in query],
            k,
            recall,
            exact,
            candidate_ids,
            _encode_filters(filters or ()),
        )
        return (
            [
                VectorHit(
                    item_id, distance, self._decode_metadata(metadata), vector, score
                )
                for item_id, distance, metadata, vector, score in hits
            ],
            _stats(stats),
        )

    async def calibrate(self, k: int = 10, samples: int = 32) -> list[dict]:
        """Measure the graph's recall at each search width and store the curve."""
        measured_k, measured_samples, points, millis = await self._handle().calibrate(
            k, samples
        )
        return [
            {
                "k": measured_k,
                "ef": ef,
                "recall": recall,
                "sd": sd,
                "p95_us": p95_us,
                "samples": samples,
                "millis": millis,
            }
            for ef, recall, sd, p95_us, samples in points
        ]

    async def create_index(self) -> dict:
        """Build the graph from the values already stored."""
        nodes, scale, millis = await self._handle().create_index()
        return {"nodes": nodes, "scale": scale, "millis": millis}

    async def rebuild(self) -> dict:
        """Rebuild the graph, dropping tombstones and renumbering nodes."""
        nodes, scale, millis = await self._handle().rebuild()
        return {"nodes": nodes, "scale": scale, "millis": millis}

    async def config(self) -> dict:
        dim, metric, m, ef_construction, exact_bytes = await self._handle().config()
        return {
            "dim": dim,
            "metric": metric,
            "m": m,
            "ef_construction": ef_construction,
            "exact_bytes": exact_bytes,
        }

    async def stats(self) -> dict:
        """Counts, tier, index state and whether the recall curve is current."""
        native = self._handle()
        pairs = await native.stats()
        raw = _stats(pairs)
        raw["collection"] = self._name
        return raw
