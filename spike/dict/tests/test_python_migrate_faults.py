"""Fault and provenance lane for the native 1.x copy migrator.

These tests exercise the failure modes the copy path must survive:

* a crashed writer's valid hot rollback journal in a ``0555`` directory;
* a symlinked source whose canonical target has a live WAL;
* a writer that keeps its descriptor across ``chmod 0555``;
* a constrained ``TMPDIR`` for both the dry run and the real copy;
* task cancellation at the publish boundary and event-loop responsiveness;
* SIGKILL during the copy, destination aliases and source digests.

They run against the installed wheel, not the source tree. The 2.5
differential lane lives in ``test_python_migrate.py``.
"""

from __future__ import annotations

import asyncio
import concurrent.futures
import gc
import hashlib
import os
import sqlite3
import subprocess
import sys
import textwrap
import threading
import time
from pathlib import Path

import pytest

from beaver_spike import BeaverReadOnlyError, PublishedNotDurable
from beaver_spike.migrate import migrate_database, plan_migration

DDL = """
CREATE TABLE beaver_blobs (
    store_name TEXT NOT NULL, key TEXT NOT NULL, data BLOB NOT NULL,
    metadata TEXT, PRIMARY KEY (store_name, key));
CREATE TABLE beaver_collection_versions (
    collection_name TEXT PRIMARY KEY, base_version INTEGER NOT NULL DEFAULT 0);
CREATE TABLE beaver_collections (
    collection TEXT NOT NULL, item_id TEXT NOT NULL, item_vector BLOB,
    metadata TEXT, PRIMARY KEY (collection, item_id));
CREATE TABLE beaver_dicts (
    dict_name TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
    expires_at REAL, PRIMARY KEY (dict_name, key));
CREATE TABLE beaver_edges (
    collection TEXT NOT NULL, source_item_id TEXT NOT NULL,
    target_item_id TEXT NOT NULL, label TEXT NOT NULL, metadata TEXT,
    PRIMARY KEY (collection, source_item_id, target_item_id, label));
CREATE VIRTUAL TABLE beaver_fts_index USING fts5(
    collection, item_id, field_path, field_content, tokenize = 'porter');
CREATE TABLE beaver_lists (
    list_name TEXT NOT NULL, item_order REAL NOT NULL, item_value TEXT NOT NULL,
    PRIMARY KEY (list_name, item_order));
CREATE TABLE beaver_lock_waiters (
    lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL, requested_at REAL NOT NULL,
    expires_at REAL NOT NULL, PRIMARY KEY (lock_name, requested_at));
CREATE TABLE beaver_logs (
    log_name TEXT NOT NULL, timestamp REAL NOT NULL, data TEXT NOT NULL,
    PRIMARY KEY (log_name, timestamp));
CREATE TABLE beaver_manager_versions (
    namespace TEXT PRIMARY KEY, version INTEGER NOT NULL DEFAULT 0);
CREATE TABLE beaver_priority_queues (
    queue_name TEXT NOT NULL, priority REAL NOT NULL, timestamp REAL NOT NULL,
    data TEXT NOT NULL);
CREATE TABLE beaver_pubsub_log (
    timestamp REAL PRIMARY KEY, channel_name TEXT NOT NULL,
    message_payload TEXT NOT NULL);
CREATE TABLE beaver_sketches (
    name TEXT PRIMARY KEY, type TEXT NOT NULL, capacity INTEGER NOT NULL,
    error_rate REAL NOT NULL, data BLOB NOT NULL);
CREATE TABLE beaver_trigrams (
    collection TEXT NOT NULL, item_id TEXT NOT NULL, field_path TEXT NOT NULL,
    trigram TEXT NOT NULL, PRIMARY KEY (collection, field_path, trigram, item_id));
CREATE TABLE beaver_vector_change_log (
    log_id INTEGER PRIMARY KEY AUTOINCREMENT, collection_name TEXT NOT NULL,
    item_id TEXT NOT NULL, operation_type INTEGER NOT NULL);
"""


def make_fixture(path: Path, bulk: int = 0) -> None:
    connection = sqlite3.connect(path)
    connection.executescript(DDL)
    connection.execute(
        "INSERT INTO beaver_dicts VALUES ('__metadata__', 'version', '\"1.3.0\"', NULL)"
    )
    connection.execute(
        "INSERT INTO beaver_dicts VALUES ('settings', 'theme', '\"dark\"', NULL)"
    )
    connection.execute("INSERT INTO beaver_lists VALUES ('events', 1.0, '\"first\"')")
    connection.execute("INSERT INTO beaver_lists VALUES ('events', 2.0, '\"second\"')")
    connection.execute(
        "INSERT INTO beaver_logs VALUES ('audit', 1.5, '{\"actor\":\"ana\"}')"
    )
    connection.execute(
        "INSERT INTO beaver_blobs VALUES ('media', 'k1', x'0001ff', '{\"n\":1}')"
    )
    connection.execute(
        "INSERT INTO beaver_collections VALUES "
        "('chunks', 'item-1', x'0000803f00000040', '{\"content\":\"Habana\"}')"
    )
    if bulk:
        connection.executemany(
            "INSERT INTO beaver_dicts VALUES ('bulk', ?, ?, NULL)",
            [(f"k{index:06}", f'"v{index}"') for index in range(bulk)],
        )
        connection.executemany(
            "INSERT INTO beaver_lists VALUES ('bulk-list', ?, ?)",
            [(index + 1.0, f'"item-{index:06}"') for index in range(bulk // 10)],
        )
    connection.commit()
    connection.close()


def digest(path: Path) -> str:
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def current_umask() -> int:
    for line in Path("/proc/self/status").read_text().splitlines():
        if line.startswith("Umask:"):
            return int(line.split()[1], 8)
    return 0o022


def run_isolated(coro) -> tuple[BaseException | None, list[dict]]:
    """Run one coroutine on a fresh loop and collect its exception handling.

    The loop owns the coroutine so the test can force async-generator shutdown,
    close the loop and run garbage collection before asserting that no Future
    exception or task was left unobserved.
    """
    errors: list[dict] = []
    loop = asyncio.new_event_loop()
    loop.set_exception_handler(lambda _loop, context: errors.append(context))
    raised: BaseException | None = None
    try:
        asyncio.set_event_loop(loop)
        try:
            loop.run_until_complete(coro)
        except BaseException as error:  # noqa: BLE001 - inspected by the test
            raised = error
        finally:
            loop.run_until_complete(loop.shutdown_asyncgens())
    finally:
        loop.close()
        asyncio.set_event_loop(None)
    gc.collect()
    gc.collect()
    return raised, errors


def leave_hot_journal(path: Path) -> None:
    script = textwrap.dedent(
        """
        import os
        import signal
        import sqlite3
        import sys

        connection = sqlite3.connect(sys.argv[1])
        connection.execute("PRAGMA journal_mode=delete")
        connection.execute("PRAGMA cache_size=1")
        connection.execute("BEGIN IMMEDIATE")
        for index in range(5000):
            connection.execute(
                "INSERT INTO beaver_dicts VALUES ('crash', ?, ?, NULL)",
                (f"k{index}", '"uncommitted"'),
            )
        os.kill(os.getpid(), signal.SIGKILL)
        """
    )
    result = subprocess.run(
        [sys.executable, "-c", script, str(path)], capture_output=True, check=False
    )
    assert result.returncode != 0, result.stderr
    journal = Path(str(path) + "-journal")
    assert journal.is_file() and journal.stat().st_size > 0, (
        result.stderr,
        sorted(p.name for p in path.parent.iterdir()),
    )


def test_hot_rollback_journal_in_a_read_only_directory_is_refused(tmp_path):
    source = tmp_path / "legacy.db"
    make_fixture(source)
    leave_hot_journal(source)
    main_before = digest(source)
    journal = Path(str(source) + "-journal")
    journal_before = digest(journal)
    source_mode = source.stat().st_mode & 0o777
    directory_mode = tmp_path.stat().st_mode & 0o777
    source.chmod(0o444)
    tmp_path.chmod(0o555)
    try:
        with pytest.raises(BeaverReadOnlyError):
            plan_migration(str(source))
        destination = tmp_path / "copy.db"
        with pytest.raises(BeaverReadOnlyError):
            asyncio.run(migrate_database(str(source), str(destination)))
        assert not destination.exists()
    finally:
        tmp_path.chmod(directory_mode)
        source.chmod(source_mode)
    assert digest(source) == main_before
    assert digest(journal) == journal_before


def test_a_symlinked_source_reads_its_canonical_live_wal(tmp_path):
    target = tmp_path / "target"
    target.mkdir()
    source = target / "legacy.db"
    make_fixture(source)
    writer = sqlite3.connect(source)
    writer.execute("PRAGMA journal_mode=wal")
    writer.execute("PRAGMA wal_autocheckpoint=0")
    writer.execute(
        "INSERT INTO beaver_dicts VALUES ('late', 'written', '\"in-wal\"', NULL)"
    )
    writer.commit()
    wal = Path(str(source) + "-wal")
    assert wal.is_file() and wal.stat().st_size > 0

    sealed = tmp_path / "sealed"
    sealed.mkdir()
    link = sealed / "link.db"
    link.symlink_to(source)
    sealed.chmod(0o555)
    destination = tmp_path / "copy.db"
    try:
        plan = plan_migration(str(link))
        assert plan.wal_bytes == wal.stat().st_size
        assert plan.dicts["late"] == 1
        asyncio.run(migrate_database(str(link), str(destination)))
    finally:
        sealed.chmod(0o755)
        writer.close()
    connection = sqlite3.connect(destination)
    value = connection.execute(
        "SELECT value FROM __beaver_dicts__ WHERE dict_name='late'"
    ).fetchone()[0]
    connection.close()
    assert value == '"in-wal"'


def test_a_writer_descriptor_across_chmod_is_not_immutability(tmp_path):
    source = tmp_path / "legacy.db"
    make_fixture(source)
    writer = sqlite3.connect(source)
    writer.execute("PRAGMA journal_mode=wal")
    writer.execute("PRAGMA wal_autocheckpoint=0")
    writer.execute(
        "INSERT INTO beaver_dicts VALUES ('late', 'before', '\"before\"', NULL)"
    )
    writer.commit()
    assert Path(str(source) + "-shm").is_file()
    output = tmp_path / "output"
    output.mkdir()
    destination = output / "copy.db"
    directory_mode = tmp_path.stat().st_mode & 0o777
    tmp_path.chmod(0o555)
    writer.execute(
        "INSERT INTO beaver_dicts VALUES ('late', 'after', '\"after-chmod\"', NULL)"
    )
    writer.commit()
    try:
        asyncio.run(migrate_database(str(source), str(destination)))
    finally:
        tmp_path.chmod(directory_mode)
        writer.close()
    connection = sqlite3.connect(destination)
    values = [
        row[0]
        for row in connection.execute(
            "SELECT value FROM __beaver_dicts__ WHERE dict_name='late' ORDER BY key"
        )
    ]
    connection.close()
    assert values == ['"after-chmod"', '"before"']


def test_plan_and_migration_do_not_need_system_temporary_space(tmp_path):
    source = tmp_path / "legacy.db"
    make_fixture(source, bulk=20_000)
    constrained = tmp_path / "tmp"
    constrained.mkdir()
    constrained.chmod(0o555)
    destination = tmp_path / "copy.db"
    script = textwrap.dedent(
        """
        import asyncio
        import sys

        from beaver_spike.migrate import migrate_database, plan_migration

        plan_migration(sys.argv[1])
        asyncio.run(migrate_database(sys.argv[1], sys.argv[2]))
        print("ok")
        """
    )
    environment = os.environ | {"TMPDIR": str(constrained)}
    result = subprocess.run(
        [sys.executable, "-c", script, str(source), str(destination)],
        capture_output=True,
        text=True,
        env=environment,
        check=False,
    )
    constrained.chmod(0o755)
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip().endswith("ok")
    assert destination.is_file()
    assert list(constrained.iterdir()) == []


@pytest.mark.asyncio
async def test_cancellation_before_publish_leaves_no_destination(tmp_path, monkeypatch):
    source = tmp_path / "legacy.db"
    make_fixture(source, bulk=100_000)
    destination = tmp_path / "copy.db"
    monkeypatch.setenv("BEAVER_MIGRATE_TEST_PACE_MS", "5")
    ticks = 0
    running = True

    async def ticker() -> None:
        nonlocal ticks
        while running:
            ticks += 1
            await asyncio.sleep(0.005)

    task = asyncio.create_task(migrate_database(str(source), str(destination)))
    tick = asyncio.create_task(ticker())
    await asyncio.sleep(0.08)
    assert not task.done(), "migration finished before cancellation"
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    running = False
    await tick
    monkeypatch.delenv("BEAVER_MIGRATE_TEST_PACE_MS")
    assert not destination.exists()
    assert ticks >= 3, "the event loop did not run during the native copy"


@pytest.mark.asyncio
async def test_cancellation_after_publish_is_a_success(tmp_path, monkeypatch):
    source = tmp_path / "legacy.db"
    make_fixture(source, bulk=20_000)
    destination = tmp_path / "copy.db"
    monkeypatch.setenv("BEAVER_MIGRATE_TEST_PACE_MS", "1")
    task = asyncio.create_task(migrate_database(str(source), str(destination)))
    while not destination.exists() and not task.done():
        await asyncio.sleep(0.001)
    task.cancel()
    try:
        report = await task
    except asyncio.CancelledError:
        assert not destination.exists()
    else:
        assert report.total_rows > 0
        assert destination.is_file()
    monkeypatch.delenv("BEAVER_MIGRATE_TEST_PACE_MS")


def test_repeated_cancellation_before_publish_leaves_no_unobserved_future(
    tmp_path, monkeypatch
):
    source = tmp_path / "legacy.db"
    make_fixture(source, bulk=100_000)
    destination = tmp_path / "copy.db"
    monkeypatch.setenv("BEAVER_MIGRATE_TEST_PACE_MS", "3")

    async def scenario():
        task = asyncio.create_task(migrate_database(str(source), str(destination)))
        await asyncio.sleep(0.08)
        assert not task.done(), "migration finished before cancellation"
        for _ in range(5):
            task.cancel()
            await asyncio.sleep(0.002)
        with pytest.raises(asyncio.CancelledError):
            await task
        assert not destination.exists()

    raised, errors = run_isolated(scenario())
    assert raised is None, raised
    assert not errors, [context.get("message") for context in errors]


def test_a_queued_cancellation_resolves_before_the_saturated_executor_drains(
    tmp_path,
):
    source = tmp_path / "legacy.db"
    make_fixture(source)
    destination = tmp_path / "copy.db"
    workers = 2

    async def scenario():
        loop = asyncio.get_running_loop()
        executor = concurrent.futures.ThreadPoolExecutor(max_workers=workers)
        loop.set_default_executor(executor)
        started = [threading.Event() for _ in range(workers)]
        release = threading.Event()

        def blocker(index: int) -> None:
            started[index].set()
            release.wait(30)

        blockers = [
            loop.run_in_executor(None, blocker, index) for index in range(workers)
        ]
        deadline = time.monotonic() + 5
        while not all(event.is_set() for event in started):
            assert time.monotonic() < deadline, "the blockers did not start"
            await asyncio.sleep(0.001)

        task = asyncio.create_task(migrate_database(str(source), str(destination)))
        try:
            await asyncio.sleep(0.05)
            assert not task.done(), "the migration started despite a saturated executor"
            for _ in range(3):
                task.cancel()
                await asyncio.sleep(0.001)
            try:
                await asyncio.wait_for(asyncio.shield(task), timeout=2)
            except asyncio.CancelledError:
                pass
            assert task.done(), "cancellation waited for a free executor thread"
            assert (
                not release.is_set()
            ), "the blockers were released before the assertion"
            assert not destination.exists()
            assert not list(tmp_path.glob(".beaver-migrate-*.db"))

            release.set()
            await asyncio.gather(*blockers)
            executor.shutdown(wait=True)
            assert not destination.exists()
            assert not list(tmp_path.glob(".beaver-migrate-*.db"))
        finally:
            release.set()
            await asyncio.gather(*blockers, return_exceptions=True)
            executor.shutdown(wait=True)
            if not task.done():
                task.cancel()
            try:
                await task
            except BaseException:
                pass

    raised, errors = run_isolated(scenario())
    assert raised is None, raised
    assert not errors, [context.get("message") for context in errors]


def test_a_native_failure_after_cancellation_reaches_the_caller(tmp_path, monkeypatch):
    source = tmp_path / "legacy.db"
    make_fixture(source)
    destination = tmp_path / "copy.db"
    entered = threading.Event()
    release = threading.Event()

    def fail(*_args, **_kwargs):
        entered.set()
        release.wait(10)
        raise OSError("native copy exploded")

    monkeypatch.setattr("beaver_spike.migrate.migrate_legacy_database", fail)

    async def scenario():
        task = asyncio.create_task(migrate_database(str(source), str(destination)))
        deadline = time.monotonic() + 5
        while not entered.is_set():
            assert time.monotonic() < deadline, "the native call did not start"
            await asyncio.sleep(0.001)
        for _ in range(3):
            task.cancel()
            await asyncio.sleep(0.001)
        assert not task.done(), "cancellation dropped a running native call"
        release.set()
        with pytest.raises(OSError, match="native copy exploded"):
            await task
        assert not destination.exists()

    raised, errors = run_isolated(scenario())
    assert raised is None, raised
    assert not errors, [context.get("message") for context in errors]


def test_cancellation_after_publish_returns_the_report_without_unobserved_future(
    tmp_path, monkeypatch
):
    source = tmp_path / "legacy.db"
    make_fixture(source, bulk=20_000)
    destination = tmp_path / "copy.db"
    monkeypatch.setenv("BEAVER_MIGRATE_TEST_PACE_MS", "1")

    async def scenario():
        task = asyncio.create_task(migrate_database(str(source), str(destination)))
        for _ in range(100_000):
            if destination.exists() or task.done():
                break
            await asyncio.sleep(0)
        assert destination.exists(), "migration did not reach the publish boundary"
        task.cancel()
        report = await task
        assert report.total_rows > 0
        assert destination.is_file()

    raised, errors = run_isolated(scenario())
    assert raised is None, raised
    assert not errors, [context.get("message") for context in errors]


def test_cancelling_at_every_batch_boundary_has_no_unobserved_future(
    tmp_path, monkeypatch
):
    source = tmp_path / "legacy.db"
    make_fixture(source, bulk=2_500)

    for boundary in range(1, 65):
        destination = tmp_path / f"copy-{boundary}.db"
        monkeypatch.setenv("BEAVER_MIGRATE_TEST_CANCEL_AFTER_BATCHES", str(boundary))

        async def scenario(target=destination):
            await migrate_database(str(source), str(target))

        raised, errors = run_isolated(scenario())
        assert not errors, (boundary, [context.get("message") for context in errors])
        if raised is None:
            assert destination.is_file(), boundary
            break
        assert isinstance(raised, asyncio.CancelledError), (boundary, raised)
        assert not destination.exists(), boundary
    else:
        pytest.fail("the migration never reached its final batch")
    monkeypatch.delenv("BEAVER_MIGRATE_TEST_CANCEL_AFTER_BATCHES")


def test_directory_sync_failure_is_a_named_oserror_with_a_complete_destination(
    tmp_path,
):
    if os.geteuid() == 0:
        pytest.skip("root can open a 0333 directory, so the fault cannot be forced")
    source = tmp_path / "legacy.db"
    make_fixture(source, bulk=2_000)
    output = tmp_path / "output"
    output.mkdir()
    destination = output / "copy.db"
    mode = output.stat().st_mode & 0o777
    # Write and execute without read: the staging file and its link succeed,
    # but opening the directory for fsync fails.
    output.chmod(0o333)
    try:
        with pytest.raises(PublishedNotDurable) as caught:
            asyncio.run(migrate_database(str(source), str(destination)))
    finally:
        output.chmod(mode)

    error = caught.value
    assert isinstance(error, OSError)
    assert str(destination) in str(error)
    assert "published and is complete" in str(error)
    assert "Do not remove or overwrite" in str(error)
    assert destination.is_file()
    connection = sqlite3.connect(destination)
    try:
        assert connection.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
    finally:
        connection.close()


def test_sigkill_leaves_no_destination_and_preserves_the_source(tmp_path):
    source = tmp_path / "legacy.db"
    make_fixture(source, bulk=50_000)
    before = digest(source)
    destination = tmp_path / "copy.db"
    script = textwrap.dedent(
        """
        import asyncio
        import sys

        from beaver_spike.migrate import migrate_database

        asyncio.run(migrate_database(sys.argv[1], sys.argv[2]))
        """
    )
    environment = os.environ | {"BEAVER_MIGRATE_TEST_PACE_MS": "10"}
    process = subprocess.Popen(
        [sys.executable, "-c", script, str(source), str(destination)],
        env=environment,
    )
    # Wait until the child has created its private staging file, so the kill
    # lands after the copy has started rather than during interpreter import.
    deadline = time.time() + 10
    while time.time() < deadline and not list(tmp_path.glob(".beaver-migrate-*.db")):
        if process.poll() is not None:
            break
        time.sleep(0.01)
    time.sleep(0.1)
    if process.poll() is None:
        process.kill()
    process.wait()
    assert process.returncode != 0
    assert not destination.exists()
    assert digest(source) == before
    connection = sqlite3.connect(source)
    assert connection.execute("SELECT COUNT(*) FROM beaver_dicts").fetchone()[0] > 0
    connection.close()
    # A hard kill may leave a private staging file; it is never the destination.
    for scratch in tmp_path.glob(".beaver-migrate-*.db"):
        assert scratch != destination


def test_destination_aliases_are_refused_and_mode_matches_umask(tmp_path):
    source = tmp_path / "legacy.db"
    make_fixture(source)
    keep = tmp_path / "keep.txt"
    keep.write_bytes(b"keep")

    alias = tmp_path / "alias.db"
    alias.symlink_to(source)
    dangling = tmp_path / "dangling.db"
    dangling.symlink_to(tmp_path / "missing")
    hard = tmp_path / "hard.db"
    os.link(source, hard)
    folder = tmp_path / "folder.db"
    folder.mkdir()

    for destination in (alias, dangling, hard, folder, source):
        with pytest.raises(FileExistsError):
            asyncio.run(migrate_database(str(source), str(destination)))
    hard.unlink()
    assert keep.read_bytes() == b"keep"

    destination = tmp_path / "copy.db"
    asyncio.run(migrate_database(str(source), str(destination)))
    assert destination.stat().st_mode & 0o777 == 0o666 & ~current_umask()
    assert keep.read_bytes() == b"keep"


def test_success_preserves_source_digests_and_writes_an_integrity_ok_copy(tmp_path):
    source = tmp_path / "legacy.db"
    make_fixture(source)
    writer = sqlite3.connect(source)
    writer.execute("PRAGMA journal_mode=wal")
    writer.execute("PRAGMA wal_autocheckpoint=0")
    writer.execute(
        "INSERT INTO beaver_dicts VALUES ('late', 'written', '\"in-wal\"', NULL)"
    )
    writer.commit()
    main = Path(source)
    wal = Path(str(source) + "-wal")
    main_before = digest(main)
    wal_before = digest(wal)
    destination = tmp_path / "copy.db"
    asyncio.run(migrate_database(str(source), str(destination)))
    assert digest(main) == main_before
    assert digest(wal) == wal_before
    writer.close()
    connection = sqlite3.connect(destination)
    assert connection.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
    assert (
        connection.execute(
            "SELECT COUNT(*) FROM __beaver_dicts__ WHERE dict_name != '__metadata__'"
        ).fetchone()[0]
        == 2
    )
    connection.close()


def test_relative_destination_uses_the_current_directory(tmp_path, monkeypatch):
    source = tmp_path / "legacy.db"
    make_fixture(source)
    monkeypatch.chdir(tmp_path)
    asyncio.run(migrate_database(str(source), "copy.db"))
    assert (tmp_path / "copy.db").is_file()
