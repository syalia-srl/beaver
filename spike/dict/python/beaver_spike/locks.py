"""Cross-process locks backed by the native Beaver engine.

One named lock stores one row per waiting handle in the released
``__beaver_lock_waiters__`` table. A handle inserts itself, polls the front of
the queue and only the owner can renew or release its row. The defaults and the
context-manager error are the ones ``beaver.locks.AsyncBeaverLock`` uses in
2.5.
"""

from __future__ import annotations

import asyncio
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from . import AsyncBeaverDB


class AsyncBeaverLock:
    """One handle on one named lock."""

    def __init__(
        self,
        name: str,
        db: "AsyncBeaverDB",
        timeout: float | None = None,
        lock_ttl: float = 60.0,
        poll_interval: float = 0.1,
    ):
        if not isinstance(name, str) or not name:
            raise ValueError("Lock name must be a non-empty string.")
        self._lock_name = name
        self._db = db
        self._timeout = timeout
        self._lock_ttl = lock_ttl
        self._poll_interval = poll_interval
        self._acquired = False
        self._native = None
        self._scope = None

    def _handle(self):
        db = self._db
        native = db._connected()
        scope = db._scopes.get(asyncio.current_task())
        target = native if scope is None else scope.tx
        if self._native is None:
            self._native = target.lock(
                self._lock_name,
                self._timeout,
                self._lock_ttl,
                self._poll_interval,
            )
            self._scope = target
        elif self._scope is not target:
            # Keep the one native handle, its waiter id and its acquired state;
            # only the scope changes. This is what lets the same owner release
            # inside a transaction and renew or release after it commits.
            if scope is None:
                self._native.bind_db(native)
            else:
                self._native.bind_tx(scope.tx)
            self._scope = target
        return self._native

    async def acquire(
        self,
        timeout: float | None = None,
        lock_ttl: float | None = None,
        poll_interval: float | None = None,
        block: bool = True,
    ) -> bool:
        """Try to take the lock. ``block=False`` probes once."""
        current_timeout = timeout if timeout is not None else self._timeout
        current_lock_ttl = lock_ttl if lock_ttl is not None else self._lock_ttl
        current_poll_interval = (
            poll_interval if poll_interval is not None else self._poll_interval
        )
        try:
            acquired = await self._handle().acquire(
                current_timeout,
                current_lock_ttl,
                current_poll_interval,
                block,
            )
        except asyncio.CancelledError:
            self._acquired = False
            raise
        self._acquired = acquired
        return acquired

    async def release(self) -> None:
        """Release this handle's row. Not holding the lock is a no-op."""
        # Do not trust ``_acquired``: a release that rolled back with its
        # transaction leaves the row behind, and the same handle must be able
        # to release it afterwards.
        try:
            await self._handle().release()
        except BaseException:
            # The delete did not succeed, so the row may still be ours. Keep
            # the claim instead of reporting a release that did not happen.
            raise
        self._acquired = False

    async def renew(self, lock_ttl: float | None = None) -> bool:
        """Extend this handle's lease; ``False`` unless it holds the lock."""
        if not self._acquired:
            return False
        ttl = lock_ttl or self._lock_ttl
        renewed = await self._handle().renew(ttl)
        self._acquired = renewed
        return renewed

    async def clear(self) -> bool:
        """Delete every waiter for this name and this handle's claim."""
        cleared = await self._handle().clear()
        self._acquired = False
        return cleared

    async def __aenter__(self) -> "AsyncBeaverLock":
        if await self.acquire():
            return self
        raise TimeoutError("Cannot acquire lock.")

    async def __aexit__(self, exc_type, exc_val, exc_tb):
        await self.release()

    def __repr__(self) -> str:
        return f"AsyncBeaverLock(name='{self._lock_name}', acquired={self._acquired})"
