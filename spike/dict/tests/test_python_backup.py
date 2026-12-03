"""C9 checks run against a fresh wheel installation."""

import asyncio
from contextlib import closing
from importlib.metadata import version
from pathlib import Path
import sqlite3

import pytest

import beaver_spike
from beaver import AsyncBeaverDB as ReferenceDB
from beaver_spike import (
    AsyncBeaverDB,
    BeaverReadOnlyError,
    CheckpointResult,
    restore_database,
)

pytestmark = pytest.mark.asyncio


def check_rows(path):
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as conn:
        assert conn.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        rows = conn.execute("SELECT id, generation FROM app ORDER BY id").fetchall()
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
                task.cancel()
                await asyncio.sleep(0)
            with pytest.raises(asyncio.CancelledError):
                await task
        assert not target.exists()
        assert list(tmp_path.glob(".beaver-backup-*")) == []


async def test_installed_25_compatible_rows_and_sketch_formats(tmp_path):
    assert "site-packages" in Path(beaver_spike.__file__).resolve().parts
    assert version("beaver-db") == "2.5.0"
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

    async with ReferenceDB(str(backup), read_only=True) as db:
        assert await db.dict("compat").get("k") == {"n": 3}
        assert await db.list("compat").get(0) == {"n": 4}
        with pytest.raises(ValueError, match="Corrupted sketch data"):
            await db.sketch("native", capacity=1000).count()

    async with ReferenceDB(str(legacy)) as db:
        await db.sketch("archived", capacity=1000).add("member")
    await restore_database(legacy, restored)
    async with ReferenceDB(str(restored), read_only=True) as db:
        assert await db.sketch("archived", capacity=1000).contains("member")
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
