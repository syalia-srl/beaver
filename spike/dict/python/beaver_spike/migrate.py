"""Migrate a beaver 1.x database to the 2.5 schema.

The copy and inspection logic live in the native core; this module only maps
the report and formats it the way ``beaver.migrate`` did. The source is resolved
to one canonical path and read through one SQLite read-only transaction, so a
plan and the copy see the same committed snapshot. A live WAL is read through
SQLite's own locks; no ``VACUUM INTO`` image is written to a system temporary
directory. The staged file is flushed and published with a no-clobber
operation. Unix applies the caller's umask and syncs the destination directory.
Windows uses a same-volume write-through move.

Use it exactly like the released 2.5 module::

    from beaver_spike.migrate import plan_migration, migrate_database

    plan_migration("old.db")                    # report only
    await migrate_database("old.db", "new.db")  # write a 2.5 copy

A source on media that cannot take SQLite's shared read lock is refused with
instructions. ``immutable=True`` is an explicit caller contract that no writer
exists or ever will; it is never inferred from permission bits or sidecars.
"""

from __future__ import annotations

import asyncio
import concurrent.futures
import json
import signal
import threading
from dataclasses import dataclass, field
from pathlib import Path

from . import BeaverIncompatibleSchemaError
from ._native import (
    MigrationCancel,
    MigrationCancelled,
    PublishedNotDurable,
    migrate_legacy_database,
    recover_real_lists as _recover_real_lists,
    plan_legacy_migration,
)

__all__ = [
    "BeaverLegacySchemaError",
    "MigrationReport",
    "PublishedNotDurable",
    "format_report",
    "migrate_database",
    "recover_real_lists",
    "plan_migration",
]


class BeaverLegacySchemaError(BeaverIncompatibleSchemaError):
    """The source is not a plain, untouched 1.x database.

    The 2.5 class was a subclass of ``BeaverIncompatibleSchemaError``; keeping
    the relationship lets a caller catch either name.
    """


@dataclass
class MigrationReport:
    """What a migration did, or (dry run) what it would do."""

    source: str
    destination: str | None
    legacy_version: str
    dry_run: bool
    wal_bytes: int | None = None
    dicts: dict[str, int] = field(default_factory=dict)
    lists: dict[str, int] = field(default_factory=dict)
    documents: dict[str, int] = field(default_factory=dict)
    vectors: dict[str, int] = field(default_factory=dict)
    copied: dict[str, int] = field(default_factory=dict)
    rebuilt: dict[str, str] = field(default_factory=dict)
    dropped: dict[str, str] = field(default_factory=dict)
    split_brain: bool = False
    modern: dict[str, dict[str, int]] = field(default_factory=dict)

    @property
    def total_rows(self) -> int:
        return (
            sum(self.dicts.values())
            + sum(self.lists.values())
            + sum(self.documents.values())
            + sum(self.vectors.values())
            + sum(self.copied.values())
        )


def _report(raw: str) -> MigrationReport:
    data = json.loads(raw)
    return MigrationReport(
        source=data["source"],
        destination=data["destination"],
        legacy_version=data["legacy_version"],
        dry_run=data["dry_run"],
        wal_bytes=data["wal_bytes"],
        dicts=data["dicts"],
        lists=data["lists"],
        documents=data["documents"],
        vectors=data["vectors"],
        copied=data["copied"],
        rebuilt=data["rebuilt"],
        dropped=data["dropped"],
        split_brain=data["split_brain"],
        modern=data["modern"],
    )


def _legacy(error: BeaverIncompatibleSchemaError) -> BeaverLegacySchemaError | None:
    text = str(error)
    markers = (
        "no beaver 1.x tables",
        "SPLIT-BRAIN",
        "has legacy 1.x tables but is missing",
        "has columns",
    )
    if any(marker in text for marker in markers):
        return BeaverLegacySchemaError(text)
    return None


def _raise_legacy(error: BeaverIncompatibleSchemaError) -> None:
    legacy = _legacy(error)
    if legacy is not None:
        raise legacy from error
    raise error


def plan_migration(source: str, *, immutable: bool = False) -> MigrationReport:
    """Inspect a 1.x database read-only and report what a migration would do.

    ``immutable=True`` asserts that the source and all its sidecars are sealed
    and no writer exists or ever will. The default uses SQLite's shared read
    lock and refuses safely when the media cannot take it.
    """
    try:
        return _report(plan_legacy_migration(str(source), bool(immutable)))
    except BeaverIncompatibleSchemaError as error:
        _raise_legacy(error)


async def _finish(
    future: concurrent.futures.Future[str],
    wrapped: asyncio.Future[str],
    token: MigrationCancel,
) -> str:
    """Wait for an already-started native call despite task cancellation.

    A thread cannot be cancelled, so the coroutine must not return a
    cancellation result until it knows whether the publish boundary was
    crossed. Repeated cancellation is absorbed while the worker runs. Once it
    stops, one outcome is delivered: the completed report when the publish won,
    the native error when one occurred, or ``CancelledError`` when the copy was
    stopped before publishing.
    """
    while True:
        try:
            return await asyncio.shield(wrapped)
        except asyncio.CancelledError:
            token.cancel()
            # If the worker has not claimed the Future yet, this wins the
            # PENDING -> CANCELLED transition and the queued invocation turns
            # into a no-op, so the coroutine can finish without waiting for a
            # free executor thread. If the worker already claimed it, cancel()
            # is a no-op and the cooperative token stops the native copy.
            future.cancel()
            if future.cancelled():
                raise


def recover_real_lists(source: str | Path, destination: str | Path) -> int:
    """Copy a released 2.0 RC file and return the converted row count.

    On the main thread, SIGINT cancels until publication starts. After that
    this call reports the completed row count or publication error. SIGKILL
    can leave private staging or a published file. Inspect the destination
    before retrying and remove abandoned staging after the process has exited.
    """
    source, destination = str(source), str(destination)
    token = MigrationCancel()
    if threading.current_thread() is not threading.main_thread():
        return _recover_real_lists(source, destination, token)

    previous = signal.getsignal(signal.SIGINT)
    if previous == signal.SIG_IGN:
        return _recover_real_lists(source, destination, token)

    def cancel(_signum, _frame):
        token.cancel()

    signal.signal(signal.SIGINT, cancel)
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as executor:
            worker = executor.submit(_recover_real_lists, source, destination, token)
            # Bound the wait so Python dispatches SIGINT even on platforms
            # where a signal does not interrupt the Future's condition wait.
            while not worker.done():
                concurrent.futures.wait([worker], timeout=0.05)
            return worker.result()
    except MigrationCancelled as error:
        raise KeyboardInterrupt() from error
    finally:
        signal.signal(signal.SIGINT, previous)


async def migrate_database(
    source: str, destination: str, *, immutable: bool = False
) -> MigrationReport:
    """Write a 2.5 copy of the 1.x database at ``source`` to ``destination``.

    The source is opened read-only and never modified. ``destination`` must not
    already exist. The native copy releases the GIL and checks a cooperative
    token at each batch and immediately before the no-clobber publish:

    * cancelled before the publish boundary: no destination can appear later;
      the coroutine raises ``asyncio.CancelledError`` after the native call has
      stopped;
    * the publish won: the coroutine returns the completed report, never a
      timeout with an ambiguous late file.
    """
    loop = asyncio.get_running_loop()
    token = MigrationCancel()
    done: concurrent.futures.Future[str] = concurrent.futures.Future()

    def run() -> None:
        # Claim PENDING -> RUNNING atomically. If the future was cancelled
        # before the worker started, leave it cancelled and do nothing.
        # Otherwise no thread can turn it into CANCELLED, so set_result and
        # set_exception cannot raise InvalidStateError.
        if not done.set_running_or_notify_cancel():
            return
        try:
            result = migrate_legacy_database(
                str(source), str(destination), bool(immutable), token
            )
        except BaseException as error:  # noqa: BLE001 - delivered to the caller
            done.set_exception(error)
        else:
            done.set_result(result)

    executor = loop.run_in_executor(None, run)

    def observe_executor(future: concurrent.futures.Future) -> None:
        # Retrieve the executor result so a worker exception is never
        # unobserved, and deliver any failure that escaped run() to the
        # awaiting coroutine instead of leaving it parked forever.
        if future.cancelled():
            if not done.done():
                done.cancel()
            return
        error = future.exception()
        if error is not None and not done.done():
            try:
                done.set_exception(error)
            except concurrent.futures.InvalidStateError:
                pass

    executor.add_done_callback(observe_executor)
    wrapped = asyncio.wrap_future(done)
    try:
        # Shield the concurrent future: a task cancellation must not cancel the
        # worker before the publish decision is known.
        raw = await asyncio.shield(wrapped)
    except asyncio.CancelledError:
        token.cancel()
        try:
            raw = await _finish(done, wrapped, token)
        except MigrationCancelled as error:
            raise asyncio.CancelledError() from error
        except BeaverIncompatibleSchemaError as error:
            _raise_legacy(error)
        return _report(raw)
    except MigrationCancelled as error:
        raise asyncio.CancelledError() from error
    except BeaverIncompatibleSchemaError as error:
        _raise_legacy(error)
    return _report(raw)


def format_report(report: MigrationReport) -> str:
    """Render a report for the terminal, matching the 2.5 wording."""
    lines: list[str] = []
    verb = "would migrate" if report.dry_run else "migrated"
    lines.append(f"source:      {report.source}  (beaver {report.legacy_version})")
    lines.append(f"destination: {report.destination or '(dry run — nothing written)'}")
    if report.wal_bytes:
        lines.append(
            f"note:        a -wal sidecar of {report.wal_bytes} bytes is present and IS "
            "included in this read.\n"
            "             Any copy of this database must carry the -wal file with it."
        )
    lines.append("")

    def section(title: str, items: dict[str, int]) -> None:
        if not items:
            return
        lines.append(f"{title} ({len(items)}):")
        for name, n in sorted(items.items()):
            lines.append(f"  {name:<48} {n:>7} rows")
        lines.append("")

    if report.split_brain:
        lines.append("*** SPLIT-BRAIN — THIS DATABASE CANNOT BE MIGRATED ***")
        lines.append("")
        lines.append(
            "It holds a beaver 1.x dataset and a beaver 2.x dataset side by side.\n"
            "A 2.x process opened the 1.x file, read it as empty, and wrote its\n"
            "data into the 2.x tables. The two sides are disjoint: neither is a\n"
            "superset of the other, and no automatic merge is possible because\n"
            "deciding which writes win is an application-level judgement.\n"
            "\n"
            "Below is what each side holds, so you can make that decision. The\n"
            "real `beaver migrate` run refuses this database by design."
        )
        lines.append("")
        lines.append("--- 1.x side (the original data) ---")
        lines.append("")

    section("dicts", report.dicts)
    section(
        (
            "lists"
            if report.split_brain
            else "lists (ordering regenerated REAL -> fractional index)"
        ),
        report.lists,
    )
    section("collections -> documents", report.documents)
    section("collections -> vectors", report.vectors)
    section("copied verbatim", report.copied)

    if not report.split_brain:
        if report.rebuilt:
            lines.append(f"rebuilt ({len(report.rebuilt)}):")
            for name, why in sorted(report.rebuilt.items()):
                lines.append(f"  {name:<28} {why}")
            lines.append("")
        if report.dropped:
            lines.append(f"dropped ({len(report.dropped)}):")
            for name, why in sorted(report.dropped.items()):
                lines.append(f"  {name:<28} {why}")
            lines.append("")

        lines.append(f"total rows {verb}: {report.total_rows}")
        return "\n".join(lines)

    lines.append("--- 2.x side (written since that accidental open) ---")
    lines.append("")
    if not report.modern:
        lines.append("  (2.x tables exist but are all empty)")
        lines.append("")
    for kind, stores in report.modern.items():
        section(kind, stores)

    lines.append(
        f"1.x side: {report.total_rows} rows   |   "
        f"2.x side: {sum(sum(store.values()) for store in report.modern.values())} rows"
    )
    lines.append("")
    lines.append(
        "No migration path exists without a human decision. Take a copy of the\n"
        "file first, then dump each side and merge deliberately. Rolling back to\n"
        "beaver 1.x loses the 2.x side; continuing with 2.x leaves the 1.x side\n"
        "unreachable. See docs/migration-1x-to-2x.md."
    )
    return "\n".join(lines)
