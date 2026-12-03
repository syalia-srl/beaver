"""The no-op cache the released 2.5 facade exposes.

``AsyncBeaverDB.cache`` is a stub in 2.5: every read misses, every write is
discarded, and the counters stay at zero. The 3.0 wheel keeps the same public
contract instead of inventing a working cache with an untested invalidation
protocol. Nothing here persists, so no cache table is duplicated in Python.
"""

from __future__ import annotations

from typing import Any, NamedTuple, Optional


class CacheStats(NamedTuple):
    """The counters a 2.5 cache reports."""

    hits: int
    misses: int
    invalidations: int
    sets: int
    pops: int

    @property
    def reads(self) -> int:
        return self.hits + self.misses

    @property
    def operations(self) -> int:
        return self.hits + self.misses + self.sets + self.pops

    @property
    def hit_rate(self) -> float:
        return 0.0 if self.reads == 0 else self.hits / self.reads

    @property
    def invalidation_rate(self) -> float:
        return 0.0 if self.reads == 0 else self.invalidations / self.operations


class DummyCache:
    """A cache object that does nothing, as in 2.5."""

    _stats = CacheStats(hits=0, misses=0, invalidations=0, sets=0, pops=0)

    def get(self, key: str) -> Optional[Any]:
        return None

    def set(self, key: str, value: Any) -> None:
        pass

    def pop(self, key: str) -> None:
        pass

    def invalidate(self) -> None:
        pass

    def touch(self) -> None:
        pass

    def stats(self) -> CacheStats:
        return self._stats


_INSTANCE = DummyCache()


def dummy_cache() -> DummyCache:
    """The process-wide no-op cache ``AsyncBeaverDB.cache`` returns."""
    return _INSTANCE
