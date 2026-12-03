"""C9 checks run against a fresh wheel installation."""

import asyncio
from contextlib import closing
from hashlib import sha256
from importlib.metadata import PackageNotFoundError, version
import os
from pathlib import Path
import sqlite3
import sys

import pytest

import beaver_spike
from beaver_spike import (
    AmbiguousSourceError,
    AsyncBeaverDB,
    BeaverReadOnlyError,
    CheckpointResult,
    restore_database,
)

from beaver_spike.migrate import migrate_database

pytestmark = pytest.mark.asyncio


def check_rows(path):
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as conn:
        assert conn.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        rows = conn.execute("SELECT id, generation FROM app ORDER BY id").fetchall()
        assert (
            conn.execute("SELECT id, generation FROM mirror ORDER BY id").fetchall()
            == rows
        )
        generation = rows[0][1]
        assert rows == [(index, generation) for index in range(128)]
        return generation


async def test_mixed_writers(tmp_path):
    source, backup, restored = (
        tmp_path / f"{name}.db" for name in ("live", "backup", "restore")
    )
    commits = 0

    async with AsyncBeaverDB(source, connection_timeout=2) as db:
        with closing(sqlite3.connect(source, isolation_level=None)) as sqlite:
            sqlite.execute("PRAGMA wal_autocheckpoint=0")
            sqlite.execute(
                """CREATE TABLE app AS WITH RECURSIVE n(i) AS (
                    SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i < 127
                ) SELECT i AS id, 0 AS generation FROM n"""
            )
            sqlite.execute("CREATE TABLE mirror AS SELECT * FROM app")
            sqlite.execute("CREATE TABLE payload AS SELECT zeroblob(33554432) AS data")
            await db.dict("secure", secret="test password").set("k", {"token": 7})
            running = True

            async def write():
                nonlocal commits
                while running:
                    async with db.transaction():
                        await db.dict("commits").set("last", commits)
                        await db.list("commits").push(commits)
                    sqlite.execute("BEGIN IMMEDIATE")
                    sqlite.execute("UPDATE app SET generation = generation + 1")
                    sqlite.execute("UPDATE mirror SET generation = generation + 1")
                    # An in-progress SQLite transaction stays open across an
                    # event-loop turn, during which the backup may pin its view.
                    await asyncio.sleep(0)
                    sqlite.execute("COMMIT")
                    commits += 1
                    await asyncio.sleep(0)

            writer = asyncio.create_task(write())
            try:
                while commits < 2:
                    await asyncio.sleep(0)
                before = commits
                async with AsyncBeaverDB(source, read_only=True) as reader:
                    await reader.backup(backup)
                await restore_database(backup, restored, sealed=True)
                assert commits > before
            finally:
                running = False
                await writer

        assert check_rows(source) == commits
        assert before <= check_rows(restored) == check_rows(backup) <= commits
        async with AsyncBeaverDB(restored, read_only=True) as copy:
            last = await copy.dict("commits").get("last")
            assert await copy.list("commits").get(last) == last
            assert await copy.dict("secure", secret="test password").get("k") == {
                "token": 7
            }
            with pytest.raises(BeaverReadOnlyError):
                await copy.checkpoint()
        assert await db.checkpoint("truncate") == CheckpointResult(False, 0, 0)


async def test_hot_wal_preserves_channel_ordering(tmp_path):
    source, backup, restored = (
        tmp_path / f"{name}.db" for name in ("live", "backup", "restore")
    )
    schema_query = """
        SELECT type, name, sql FROM sqlite_schema WHERE name IN (
            '__beaver_pubsub_order__', 'beaver_pubsub_order_insert',
            'beaver_pubsub_order_delete', 'idx_pubsub_channel_timestamp'
        ) ORDER BY name
    """
    order_query = "SELECT seq, timestamp FROM __beaver_pubsub_order__ ORDER BY seq"
    sequence_query = (
        "SELECT seq FROM sqlite_sequence WHERE name='__beaver_pubsub_order__'"
    )
    insert = "INSERT INTO __beaver_pubsub_log__ VALUES (?, 'ordered', ?)"
    delete = "DELETE FROM __beaver_pubsub_log__ WHERE timestamp = ?"

    async with AsyncBeaverDB(source) as db:
        await db.checkpoint("truncate")
        with closing(sqlite3.connect(source, isolation_level=None)) as writer:
            writer.execute("PRAGMA wal_autocheckpoint=0")
            writer.executemany(
                insert, [(1, '"keep"'), (2, '"delete"'), (3, '"delete"')]
            )
            writer.executemany(delete, [(2,), (3,)])
            assert source.with_suffix(".db-wal").stat().st_size > 32
            schema = writer.execute(schema_query).fetchall()
            assert sorted(row[0] for row in schema) == [
                "index",
                "table",
                "trigger",
                "trigger",
            ]
            assert writer.execute(order_query).fetchall() == [(1, 1.0)]
            assert writer.execute(sequence_query).fetchone() == (3,)
            await db.backup(backup)
            await restore_database(backup, restored, sealed=True)

    for path in (backup, restored):
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as copy:
            assert copy.execute("PRAGMA integrity_check").fetchone() == ("ok",)
            assert copy.execute(schema_query).fetchall() == schema
            assert copy.execute(order_query).fetchall() == [(1, 1.0)]
            assert copy.execute(sequence_query).fetchone() == (3,)

    async with AsyncBeaverDB(restored) as db:
        channel = db.channel("ordered")
        async with asyncio.timeout(5):
            subscription = channel.listen()
            message = asyncio.create_task(anext(subscription))
            try:
                while channel._listener_count < 1:
                    await asyncio.sleep(0)
                with closing(sqlite3.connect(restored, isolation_level=None)) as writer:
                    writer.execute(insert, (4, '"live"'))
                    assert writer.execute(order_query).fetchall() == [
                        (1, 1.0),
                        (4, 4.0),
                    ]
                    assert writer.execute(sequence_query).fetchone() == (4,)
                    assert (await message).payload == "live"
                    writer.execute(delete, (4,))
                    assert writer.execute(order_query).fetchall() == [(1, 1.0)]
            finally:
                message.cancel()
                await asyncio.gather(message, return_exceptions=True)
                await subscription.aclose()


async def test_checkpoint_faults_and_cancellation(tmp_path):
    source = tmp_path / "source.db"
    target = tmp_path / "target.db"
    async with AsyncBeaverDB(source, connection_timeout=0) as db:
        await db.dict("data").set("k", 1)
        with closing(sqlite3.connect(source)) as reader:
            reader.execute("BEGIN")
            reader.execute("SELECT * FROM __beaver_dicts__").fetchall()
            await db.dict("data").set("k", 2)
            result = await db.checkpoint("truncate")
            assert result.busy
            assert result.log_frames > result.checkpointed_frames
        with pytest.raises(ValueError):
            await db.checkpoint("invented")
        with pytest.raises(FileExistsError):
            await db.backup(source)
        target.symlink_to(tmp_path / "missing")
        with pytest.raises(FileExistsError):
            await restore_database(source, target)
        target.unlink()
        with pytest.raises(BeaverReadOnlyError):
            await restore_database(source, target, sealed=True)

        # Hold the only connection so cancellation is guaranteed to win while
        # the worker is attempting to start. Use a no-timeout backup handle.
        async with AsyncBeaverDB(source) as queued:
            async with queued.transaction():
                with pytest.raises(RuntimeError, match="active transaction"):
                    await queued.backup(target)
                task = asyncio.create_task(queued.backup(target))
                await asyncio.sleep(0)
                for _ in range(3):
                    task.cancel()
                    await asyncio.sleep(0)
                done, _ = await asyncio.wait({task}, timeout=2)
                assert task in done, "backup cancellation waited for the lease owner"
                with pytest.raises(asyncio.CancelledError):
                    await task
                assert await queued.dict("data").get("k") == 2
            await queued.backup(tmp_path / "subsequent.db")
        assert not target.exists()
        assert list(tmp_path.glob(".beaver-backup-*")) == []


async def test_installed_25_compatible_rows_and_sketch_formats(tmp_path):
    assert "site-packages" in Path(beaver_spike.__file__).resolve().parts
    reference_python = os.environ.get("C9_REFERENCE_PYTHON")
    if reference_python is None:
        try:
            if version("beaver-db") != "2.5.0":
                pytest.skip("Beaver 2.5 reference unavailable")
        except PackageNotFoundError:
            pytest.skip("Beaver 2.5 reference unavailable")
        reference_python = sys.executable

    async def reference(action, path):
        process = await asyncio.create_subprocess_exec(
            reference_python,
            "-c",
            """
import asyncio
from importlib.metadata import version
import sys
from beaver import AsyncBeaverDB

async def run():
    assert version("beaver-db") == "2.5.0"
    action, path = sys.argv[1:]
    async with AsyncBeaverDB(path, read_only=action != "create") as db:
        if action == "compat":
            assert await db.dict("compat").get("k") == {"n": 3}
            assert await db.list("compat").get(0) == {"n": 4}
            try:
                await db.sketch("native", capacity=1000).count()
            except ValueError as error:
                assert "Corrupted sketch data" in str(error)
            else:
                raise AssertionError("2.5 accepted a 3.0 sketch")
        elif action == "create":
            await db.sketch("archived", capacity=1000).add("member")
        else:
            assert await db.sketch("archived", capacity=1000).contains("member")

asyncio.run(run())
""",
            action,
            str(path),
        )
        assert await process.wait() == 0

    native, backup, legacy, restored, upgraded = (
        tmp_path / f"{name}.db"
        for name in ("native", "backup", "legacy", "restore", "upgraded")
    )
    async with AsyncBeaverDB(native) as db:
        await db.dict("compat").set("k", {"n": 3})
        await db.list("compat").push({"n": 4})
        sketch = db.sketch("native", capacity=1000, encoding="json")
        await sketch.add("member")
        await sketch.flush()
        await db.backup(backup)

    await reference("compat", backup)
    await reference("create", legacy)
    await restore_database(legacy, restored)
    await reference("read", restored)
    async with AsyncBeaverDB(restored, read_only=True) as db:
        # 2.5 hashed JSON bytes, including the quotes for a string. Let 3.0
        # discover the archived shape from the payload rather than request a
        # new 3.0 shape with the same capacity.
        assert await db.sketch("archived").contains(b'"member"')
        await db.backup(upgraded)
    with closing(sqlite3.connect(upgraded)) as conn:
        assert conn.execute("SELECT name FROM __beaver_sketches_v2__").fetchall() == [
            ("archived",)
        ]
        assert conn.execute("SELECT name FROM __beaver_sketches__").fetchall() == []
    print(
        "2.5 read_only: 3.0 dictionary/list accepted; native sketch rejected; 2.5 sketch survives raw restore and remains archived in 3.0"
    )


@pytest.mark.skipif(
    sys.platform != "linux", reason="Linux WAL and hard-link regression"
)
async def test_live_wal_with_hard_link_is_refused_before_open(tmp_path):
    source, alias, symbolic, target = (
        tmp_path / f"{name}.db" for name in ("live", "alias", "symlink", "copy")
    )
    async with AsyncBeaverDB(source) as db:
        await db.dict("data").set("k", "checkpointed")
    writer = await asyncio.create_subprocess_exec(
        sys.executable,
        "-u",
        "-c",
        r"""
import sqlite3, sys
conn = sqlite3.connect(sys.argv[1], isolation_level=None)
assert conn.execute("PRAGMA journal_mode=WAL").fetchone() == ("wal",)
conn.execute("PRAGMA wal_autocheckpoint=0")
conn.executescript("CREATE TABLE app(id); INSERT INTO app VALUES (1)")
assert conn.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone() == (0, 0, 0)
conn.execute("INSERT INTO app VALUES (2)")
print("committed")
assert sys.stdin.read() == ""
conn.close()
""",
        str(source),
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
    )

    def rows(path):
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as conn:
            return conn.execute("SELECT id FROM app ORDER BY id").fetchall()

    def digests():
        return {p.name: sha256(p.read_bytes()).hexdigest() for p in tmp_path.iterdir()}

    try:
        assert await asyncio.wait_for(writer.stdout.readline(), 10) == b"committed\n"
        assert source.with_suffix(".db-wal").stat().st_size > 0
        # The main file alone is genuinely stale. A symlink to the legitimate
        # single-link pathname still resolves to its live WAL.
        with closing(
            sqlite3.connect(source.as_uri() + "?immutable=1", uri=True)
        ) as conn:
            assert conn.execute("SELECT id FROM app").fetchall() == [(1,)]
        symbolic.symlink_to(source)
        await restore_database(symbolic, target)
        assert rows(target) == [(1,), (2,)]
        target.unlink()

        async with AsyncBeaverDB(source, read_only=True) as opened:
            alias.hardlink_to(source)
            symbolic.unlink()
            symbolic.symlink_to(alias)
            assert os.path.samefile(source, alias)
            before = digests()
            for path in (source, alias, symbolic):
                for sealed in (False, True):
                    with pytest.raises(AmbiguousSourceError):
                        await restore_database(path, target, sealed=sealed)
                    with pytest.raises(AmbiguousSourceError):
                        await migrate_database(path, target, immutable=sealed)
                for read_only in (False, True):
                    with pytest.raises(AmbiguousSourceError):
                        async with AsyncBeaverDB(path, read_only=read_only):
                            pytest.fail("opened a multiply linked database")
            with pytest.raises(AmbiguousSourceError):
                await opened.backup(target)
            assert not target.exists()
            assert digests() == before
    finally:
        if writer.returncode is None:
            writer.stdin.close()
        await asyncio.wait_for(writer.wait(), 10)
    assert writer.returncode == 0


@pytest.mark.skipif(
    sys.platform != "linux", reason="requires Linux fsync interposition"
)
@pytest.mark.parametrize(
    ("point", "outcome"),
    [
        ("stage", "cancelled"),
        ("stage", "io-error"),
        ("stage", "competing"),
        ("directory", "published"),
        ("directory", "not-durable"),
    ],
)
async def test_publication_boundary(tmp_path, point, outcome):
    import subprocess

    shim = tmp_path / "fsync.so"
    subprocess.run(
        [
            "cc",
            "-shared",
            "-fPIC",
            str(Path(__file__).with_name("backup_fsync.c")),
            "-o",
            str(shim),
            "-ldl",
        ],
        check=True,
    )
    output = tmp_path / "output"
    output.mkdir()
    env = dict(
        os.environ,
        LD_PRELOAD=str(shim),
        C9_SYNC_DIRECTORY=str(output),
        C9_SYNC_POINT=point,
    )
    if outcome in ("not-durable", "io-error"):
        env["C9_SYNC_FAIL"] = "1"
    process = await asyncio.create_subprocess_exec(
        sys.executable,
        "-c",
        """
import asyncio
import sqlite3
import sys
from contextlib import closing
from pathlib import Path
from beaver_spike import AsyncBeaverDB, PublishedNotDurable, restore_database

async def run():
    output = Path(sys.argv[1])
    outcome = sys.argv[2]
    source, target = output.parent / "source.db", output / "copy.db"
    errors = []
    asyncio.get_running_loop().set_exception_handler(lambda _, ctx: errors.append(ctx))
    async with AsyncBeaverDB(source) as db:
        await db.dict("data").set("k", 7)
        handles = [asyncio.create_task(db.backup(target))]
        if outcome == "competing":
            handles.append(asyncio.create_task(restore_database(source, target)))
        try:
            async with asyncio.timeout(5):
                while len(list(output.glob("sync-*"))) < len(handles):
                    assert all(not task.done() for task in handles)
                    await asyncio.sleep(.005)
            if outcome in ("cancelled", "published", "not-durable"):
                for _ in range(3):
                    assert handles[0].cancel()
                    await asyncio.sleep(0)
        finally:
            (output / "release").touch()
        results = await asyncio.gather(*handles, return_exceptions=True)
        if outcome == "competing":
            assert results.count(None) == 1, results
            assert sum(isinstance(result, FileExistsError) for result in results) == 1, results
        elif outcome == "cancelled":
            assert isinstance(results[0], asyncio.CancelledError), results
        elif outcome == "io-error":
            assert type(results[0]) is OSError, results
        elif outcome == "not-durable":
            assert isinstance(results[0], PublishedNotDurable), results
            assert str(target) in str(results[0])
        else:
            assert results == [None], results
        assert await db.dict("data").get("k") == 7
    assert not list(output.glob(".beaver-backup-*"))
    assert not errors, errors
    if outcome in ("cancelled", "io-error"):
        assert not target.exists()
    else:
        with closing(sqlite3.connect(target)) as sqlite:
            assert sqlite.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        async with AsyncBeaverDB(target, read_only=True) as db:
            assert await db.dict("data").get("k") == 7

asyncio.run(run())
""",
        str(output),
        outcome,
        env=env,
    )
    try:
        assert await asyncio.wait_for(process.wait(), 20) == 0
    finally:
        if process.returncode is None:
            process.kill()
            await process.wait()
