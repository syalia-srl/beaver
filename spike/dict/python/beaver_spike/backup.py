"""Async SQLite maintenance for the native Beaver engine."""

import asyncio
from dataclasses import dataclass
from pathlib import Path

from ._native import MigrationCancel, MigrationCancelled, restore


@dataclass(frozen=True)
class CheckpointResult:
    """SQLite's WAL checkpoint result, with -1 frame counts when no WAL exists."""

    busy: bool
    log_frames: int
    checkpointed_frames: int


async def _copy(start) -> None:
    token = MigrationCancel()
    worker = start(token)
    while True:
        try:
            # Await the publication decision even if the caller cancels again.
            await asyncio.shield(worker)
            return
        except MigrationCancelled as error:
            raise asyncio.CancelledError() from error
        except asyncio.CancelledError:
            token.cancel()
            if worker.cancelled():
                raise


async def restore_database(
    source: str | Path, destination: str | Path, *, sealed: bool = False
) -> None:
    """Restore a consistent SQLite snapshot to a new private destination.

    With sealed=True, the caller guarantees that the source stays writer-free.
    The default uses SQLite's read locks and includes committed WAL data.
    Cancellation waits for cleanup or returns success if publication won.
    """
    await _copy(lambda token: restore(str(source), str(destination), sealed, token))
