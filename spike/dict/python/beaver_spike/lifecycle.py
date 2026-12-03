"""The 2.5 manager lifecycle, delegated to the shared Rust lock core.

Every 2.5 data manager inherits ``locked``, ``acquire``, ``release``,
``renew``, ``cache`` and the async context manager from ``AsyncBeaverBase``.
The lock names and defaults below are the released ones:

    __lock__<kind>__<name>            public, no timeout, 60 s TTL, 0.1 s poll
    __internal_lock__<kind>__<name>   internal, 5 s timeout/TTL, 0.005 s poll

The storage is ``__beaver_lock_waiters__`` and the implementation is the Rust
``Lock`` handle, so the wheel does not keep a second lock table or a Python
polling loop. ``AsyncBeaverLock`` gives each asyncio task its own logical owner;
a manager's ``locked`` and the lock calls follow the calling task, and two
tasks that share one manager therefore contend instead of sharing one row.
"""

from __future__ import annotations

import asyncio
from contextlib import asynccontextmanager
from functools import wraps
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from .cache import DummyCache


class _LifecycleMixin:
    """``AsyncBeaverBase``'s public lifecycle over the native lock."""

    def _init_lifecycle(self) -> None:
        kind = type(self).__name__.replace("AsyncBeaver", "").lower()
        name = getattr(self, "_name", None)
        if name is None:
            name = self._lock_name
        self._lifecycle_topic = f"{kind}:{name}"
        self._lock = self._db.lock(f"__lock__{kind}__{name}")
        self._internal_lock = self._db.lock(
            f"__internal_lock__{kind}__{name}",
            timeout=5.0,
            lock_ttl=5.0,
            poll_interval=0.005,
        )

    @property
    def locked(self) -> bool:
        """Whether the calling task holds this manager's public lock."""
        return self._lock._acquired

    @property
    def cache(self) -> "DummyCache":
        """The 2.5 no-op cache for this manager's topic."""
        return self._db.cache(self._lifecycle_topic)

    async def acquire(
        self,
        timeout: float | None = None,
        lock_ttl: float | None = None,
        poll_interval: float | None = None,
        block: bool = True,
    ) -> bool:
        """Acquire the public inter-process lock on this manager."""
        return await self._lock.acquire(
            timeout=timeout,
            lock_ttl=lock_ttl,
            poll_interval=poll_interval,
            block=block,
        )

    async def release(self) -> None:
        """Release the calling task's public lock. Owning nothing is a no-op."""
        await self._lock.release()

    async def renew(self, lock_ttl: float | None = None) -> bool:
        """Extend the calling task's lease; ``False`` if its row is gone."""
        return await self._lock.renew(lock_ttl)

    async def __aenter__(self) -> "_LifecycleMixin":
        if await self.acquire():
            return self
        raise TimeoutError(f"Failed to acquire public lock for '{self._name}'")

    async def __aexit__(self, exc_type, exc_val, exc_tb) -> None:
        await self.release()


@asynccontextmanager
async def _mutation_lock(manager):
    """Use the 2.5 internal waiter name around a native atomic write."""
    lock = manager._internal_lock
    if lock._acquired:
        yield
        return

    task = asyncio.current_task()
    try:
        async with lock:
            yield
    finally:
        # This lease starts and ends with the write, including within a
        # transaction. Keeping its native handle would pin the open database.
        task.remove_done_callback(lock._forget)
        lock._forget(task)


def _locked_mutation(method):
    @wraps(method)
    async def wrapper(self, *args, **kwargs):
        async with _mutation_lock(self):
            return await method(self, *args, **kwargs)

    return wrapper
