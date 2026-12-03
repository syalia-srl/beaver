"""Cross-process locks backed by the native Beaver engine.

One named lock stores one row per logical owner in the released
``__beaver_lock_waiters__`` table. An owner inserts its row, polls the front of
the queue and only its own row can be renewed or released.

An ``AsyncBeaverLock`` is a factory for logical owners, one per asyncio task.
Every task that uses the object keeps its own native handle, its own waiter id
and its own acquired flag, rebound to that task's current transaction and kept
across that task's transaction boundaries. Two tasks sharing one
``AsyncBeaverLock`` therefore contend for the name instead of sharing one row:
the loser's probe, renew or release matches nothing and leaves the owner's row
alone. The binding is dropped when the task finishes, and a cancelled wait
removes the row it inserted. A task that exits while holding leaves a lease
that the next owner reaps when it expires, as a crashed process does.

A nested transaction in the same task is the root transaction, not a second
writer: the binding follows it, so an owner that acquires inside a nested
context keeps its row when that context exits and the root later commits.
``renew`` asks the row, not the local flag, so a release that rolled back with
its transaction restores the row and the same owner can renew or release it
again.
"""

from __future__ import annotations

import asyncio
from typing import TYPE_CHECKING
from weakref import WeakKeyDictionary

if TYPE_CHECKING:
    from . import AsyncBeaverDB
from .events import _EventsPortalMixin


class _TaskOwner:
    """One task's logical owner: a native handle and the scope it joined."""

    __slots__ = ("lock", "scope")

    def __init__(self, lock, scope):
        self.lock = lock
        self.scope = scope


class AsyncBeaverLock(_EventsPortalMixin):
    """One handle on one named lock, with one logical owner per task."""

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
        self._owners = WeakKeyDictionary()

    @property
    def _acquired(self) -> bool:
        """Whether the calling task currently holds the lock."""
        try:
            task = asyncio.current_task()
        except RuntimeError:
            # No running loop: no task can own anything here.
            return False
        owner = None if task is None else self._owners.get(task)
        return owner is not None and owner.lock.acquired()

    def _forget(self, task):
        # Drop the native handle when its task ends. A wait that was cancelled
        # already removed its row; a holder that exits leaves its lease.
        self._owners.pop(task, None)

    def _handle(self):
        db = self._db
        task = asyncio.current_task()
        if task is None:
            raise RuntimeError("a lock operation must run inside an asyncio task")
        native = db._connected()
        scope = db._scopes.get(task)
        target = native if scope is None else scope.tx
        owner = self._owners.get(task)
        if owner is None:
            handle = target.lock(
                self._lock_name,
                self._timeout,
                self._lock_ttl,
                self._poll_interval,
            )
            owner = _TaskOwner(handle, target)
            self._owners[task] = owner
            task.add_done_callback(self._forget)
        elif owner.scope is not target:
            # Keep this task's one native handle, its waiter id and its
            # acquired state; only the scope changes. This is what lets the
            # same owner release inside a transaction and renew or release
            # after it commits, and it never touches another task's binding.
            if scope is None:
                owner.lock.bind_db(native)
            else:
                owner.lock.bind_tx(scope.tx)
            owner.scope = target
        return owner.lock

    async def acquire(
        self,
        timeout: float | None = None,
        lock_ttl: float | None = None,
        poll_interval: float | None = None,
        block: bool = True,
    ) -> bool:
        """Try to take the lock as the calling task's owner.

        ``block=False`` probes once. A cancelled wait drops its native future,
        which removes this owner's row; it never held the lock.
        """
        current_timeout = timeout if timeout is not None else self._timeout
        current_lock_ttl = lock_ttl if lock_ttl is not None else self._lock_ttl
        current_poll_interval = (
            poll_interval if poll_interval is not None else self._poll_interval
        )
        return await self._handle().acquire(
            current_timeout,
            current_lock_ttl,
            current_poll_interval,
            block,
        )

    async def release(self) -> None:
        """Release the calling task's row. Owning nothing is a no-op."""
        # Do not trust ``_acquired``: a release that rolled back with its
        # transaction leaves the row behind, and the same owner must be able to
        # release it afterwards. A task with no binding has no row to remove,
        # so it never creates one here and never touches another owner's row.
        task = asyncio.current_task()
        if task is None or self._owners.get(task) is None:
            return
        await self._handle().release()

    async def renew(self, lock_ttl: float | None = None) -> bool:
        """Extend this owner's lease; ``False`` unless its row is still there."""
        # Ask the row, not the flag: a release that rolled back with its
        # transaction restores the row while the local flag is already false,
        # and the same owner must still be able to renew it. A task with no
        # binding has no row, so it never creates one here and never touches
        # another owner's row.
        task = asyncio.current_task()
        if task is None or self._owners.get(task) is None:
            return False
        ttl = lock_ttl or self._lock_ttl
        return await self._handle().renew(ttl)

    async def clear(self) -> bool:
        """Delete every waiter for this name and this owner's claim."""
        return await self._handle().clear()

    async def __aenter__(self) -> "AsyncBeaverLock":
        if await self.acquire():
            return self
        raise TimeoutError("Cannot acquire lock.")

    async def __aexit__(self, exc_type, exc_val, exc_tb):
        await self.release()

    def __repr__(self) -> str:
        return f"AsyncBeaverLock(name='{self._lock_name}', acquired={self._acquired})"
