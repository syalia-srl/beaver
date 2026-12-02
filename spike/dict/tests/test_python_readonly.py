"""Read-only opens through the installed 3.0 wheel (issue #88)."""

import asyncio
import contextlib
import hashlib
import os
import sqlite3
from pathlib import Path

import pytest

from beaver_spike import (
    AsyncBeaverDB,
    BeaverIncompatibleSchemaError,
    BeaverReadOnlyError,
)


def fingerprint(path: Path) -> dict[str, str]:
    """The SHA-256 of the database and every sidecar, so a byte change shows."""
    return {
        entry.name: hashlib.sha256(entry.read_bytes()).hexdigest()
        for entry in sorted(path.parent.iterdir())
        if entry.is_file()
    }


def run_sql(path: Path, *statements: str) -> None:
    """Run fixture SQL and close, so no connection keeps a sidecar alive."""
    connection = sqlite3.connect(path)
    try:
        for statement in statements:
            connection.execute(statement)
        connection.commit()
    finally:
        connection.close()


async def build(path: Path) -> None:
    async with AsyncBeaverDB(str(path)) as db:
        await db.dict("sealed").set("first", {"n": 1})
        await db.list("letters").push("a")
        await db.queue("jobs").put({"n": 1}, 0.0)
        await db.log("events").log({"n": 1})
        await db.blob("files").put("one", b"\x01\x02\x03")
        await db.graph("g").link("a", "b", "edge")
        await db.docs("d").index(id="doc", body={"title": "hello"})
        await db.vectors("v").set("v1", [1.0, 2.0])
        await db.sketch("s").add(b"member")
        await db.sketch("s").flush()
        await db.channel("c").publish("hello")


async def connect_read_only(path: Path) -> AsyncBeaverDB:
    return await AsyncBeaverDB(str(path), read_only=True).connect()


@contextlib.contextmanager
def sealed(path: Path):
    os.chmod(path, 0o444)
    os.chmod(path.parent, 0o555)
    try:
        yield
    finally:
        os.chmod(path.parent, 0o755)
        os.chmod(path, 0o644)


@pytest.mark.asyncio
async def test_sealed_file_reads_every_modality_and_refuses_every_write(tmp_path):
    path = tmp_path / "sealed.db"
    await build(path)
    before = fingerprint(path)

    with sealed(path):
        async with AsyncBeaverDB(str(path), read_only=True) as db:
            assert db.read_only is True
            assert await db.dict("sealed").get("first") == {"n": 1}
            assert await db.list("letters").get(0) == "a"
            assert await db.log("events").count() == 1
            assert await db.blob("files").get("one") == b"\x01\x02\x03"
            edge = await db.graph("g").get("a", "b", "edge")
            assert edge.target == "b"
            assert (await db.docs("d").get("doc")).body == {"title": "hello"}
            assert await db.vectors("v").get("v1") == [1.0, 2.0]
            assert await db.sketch("s").contains(b"member")
            assert await db.channel("c").count() == 1

            with pytest.raises(BeaverReadOnlyError):
                await db.dict("sealed").set("second", 2)
            with pytest.raises(BeaverReadOnlyError):
                await db.list("letters").push("b")
            with pytest.raises(BeaverReadOnlyError):
                await db.queue("jobs").put({"n": 2}, 0.0)
            with pytest.raises(BeaverReadOnlyError):
                await db.log("events").log({"n": 2})
            with pytest.raises(BeaverReadOnlyError):
                await db.blob("files").put("two", b"\x04")
            with pytest.raises(BeaverReadOnlyError):
                await db.graph("g").link("b", "c", "edge")
            with pytest.raises(BeaverReadOnlyError):
                await db.docs("d").index(id="other", body={})
            with pytest.raises(BeaverReadOnlyError):
                await db.vectors("v").set("v2", [3.0, 4.0])
            with pytest.raises(BeaverReadOnlyError):
                await db.sketch("s").add(b"another")
            with pytest.raises(BeaverReadOnlyError):
                await db.channel("c").publish("no")
            with pytest.raises(BeaverReadOnlyError):
                await db.lock("l").acquire(block=False)
            with pytest.raises(BeaverReadOnlyError):
                async with db.transaction():
                    pass

    assert fingerprint(path) == before
    assert sorted(entry.name for entry in tmp_path.iterdir()) == ["sealed.db"]


@pytest.mark.asyncio
async def test_missing_file_is_not_found_and_memory_is_refused(tmp_path):
    with pytest.raises(FileNotFoundError):
        await AsyncBeaverDB(str(tmp_path / "missing.db"), read_only=True).connect()
    assert not (tmp_path / "missing.db").exists()
    with pytest.raises(ValueError):
        await AsyncBeaverDB(":memory:", read_only=True).connect()


async def write_hot_wal(path: Path) -> sqlite3.Connection:
    writer = sqlite3.connect(path, isolation_level=None)
    writer.execute("PRAGMA wal_autocheckpoint=0")
    writer.execute(
        "INSERT INTO __beaver_dicts__(dict_name, key, value, expires_at) "
        "VALUES ('sealed', 'second', '2', NULL)"
    )
    return writer


@pytest.mark.asyncio
async def test_hot_wal_is_refused_and_a_checkpointed_file_reads(tmp_path):
    path = tmp_path / "hot.db"
    await build(path)
    run_sql(path, "PRAGMA wal_checkpoint(TRUNCATE)")

    writer = await write_hot_wal(path)
    try:
        assert (tmp_path / "hot.db-wal").stat().st_size > 32
        before = fingerprint(path)
        with pytest.raises(BeaverReadOnlyError, match="checkpoint|pending"):
            await AsyncBeaverDB(str(path), read_only=True).connect()
        assert fingerprint(path) == before
        writer.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    finally:
        writer.close()

    async with AsyncBeaverDB(str(path), read_only=True) as db:
        assert await db.dict("sealed").get("first") == {"n": 1}
        assert await db.dict("sealed").get("second") == 2


@pytest.mark.asyncio
async def test_partial_foreign_historical_and_legacy_schemas_are_refused(tmp_path):
    async def refused(path: Path, digest: dict[str, str]) -> None:
        with pytest.raises((BeaverIncompatibleSchemaError, BeaverReadOnlyError)):
            await AsyncBeaverDB(str(path), read_only=True).connect()
        assert fingerprint(path) == digest

    path = tmp_path / "partial.db"
    await build(path)
    run_sql(path, "DROP TABLE __beaver_edges__")
    await refused(path, fingerprint(path))

    path = tmp_path / "foreign.db"
    await build(path)
    run_sql(path, "ALTER TABLE __beaver_dicts__ ADD COLUMN extra TEXT")
    await refused(path, fingerprint(path))

    path = tmp_path / "version.db"
    await build(path)
    run_sql(path, "PRAGMA user_version=2")
    await refused(path, fingerprint(path))

    path = tmp_path / "legacy.db"
    await build(path)
    run_sql(path, "CREATE TABLE beaver_dicts (dict_name TEXT, key TEXT)")
    await refused(path, fingerprint(path))

    path = tmp_path / "sketch25.db"
    await build(path)
    run_sql(path, "UPDATE __beaver_sketches__ SET data = x'00'")
    await refused(path, fingerprint(path))
    connection = sqlite3.connect(path)
    try:
        aside = connection.execute(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema "
            "WHERE name='__beaver_sketches_v2__')"
        ).fetchone()[0]
    finally:
        connection.close()
    assert aside == 0

    path = tmp_path / "hot-journal.db"
    await build(path)
    Path(f"{path}-journal").write_bytes(b"hot")
    await refused(path, fingerprint(path))


@pytest.mark.asyncio
async def test_an_existing_25_file_is_refused_then_reads_after_one_writable_open(
    tmp_path,
):
    beaver = pytest.importorskip("beaver")
    path = tmp_path / "beaver25.db"
    with beaver.BeaverDB(str(path)) as db:
        db.dict("legacy")["k"] = {"n": 1}
    run_sql(path, "PRAGMA wal_checkpoint(TRUNCATE)")
    before = fingerprint(path)

    with pytest.raises(BeaverIncompatibleSchemaError):
        await AsyncBeaverDB(str(path), read_only=True).connect()
    assert fingerprint(path) == before

    async with AsyncBeaverDB(str(path)) as db:
        assert await db.dict("legacy").get("k") == {"n": 1}

    async with AsyncBeaverDB(str(path), read_only=True) as db:
        assert db.read_only is True
        assert await db.dict("legacy").get("k") == {"n": 1}
