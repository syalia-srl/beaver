"""Read-only opens through the installed 3.0 wheel (issue #88, review #89).

The default mode uses SQLite's own read-only connection: shared locks, the
committed WAL, and a stable snapshot only inside a read transaction. A writer
that was open before the reader, or one that starts after it, must read
correctly. `sealed=True` is the explicit immutable contract for read-only
media. A real 2.5 archive is read from a private `VACUUM INTO` snapshot.
"""

import asyncio
import contextlib
import hashlib
import os
import sqlite3
import time
from pathlib import Path

import pytest

import reference25

from beaver import (
    AsyncBeaverDB,
    BeaverIncompatibleSchemaError,
    BeaverReadOnlyError,
    CredentialError,
    q,
)

SECRET = "correct horse battery staple"
OPS = Path(__file__).with_name("released25_ops.py")
needs_25 = pytest.mark.skipif(
    reference25.interpreter() is None,
    reason="the differential lane needs an interpreter with beaver-db==2.5.0",
)


def fingerprint(path: Path) -> dict[str, str]:
    """The SHA-256 of the database and every sidecar, so a byte change shows."""
    return {
        entry.name: hashlib.sha256(entry.read_bytes()).hexdigest()
        for entry in sorted(path.parent.iterdir())
        if entry.is_file()
    }


def data_fingerprint(path: Path) -> dict[str, str]:
    """The digest without SQLite's empty coordination files."""
    return {
        name: digest
        for name, digest in fingerprint(path).items()
        if not name.endswith("-shm")
        and not (
            name.endswith(("-wal", "-journal"))
            and (path.parent / name).stat().st_size == 0
        )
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
        await db.dict("locked", secret=SECRET).set("credential", {"role": "admin"})
        await db.list("letters").push("a")
        await db.queue("jobs").put({"n": 1}, 0.0)
        events = db.log("events", indexed=["n"])
        await events.log({"n": 1})
        await events.reindex(None)
        await db.log("plain").log({"n": 1})
        await db.blob("files").put("one", b"\x01\x02\x03")
        await db.graph("g").link("a", "b", "edge")
        await db.docs("d").index(id="doc", body={"title": "hello"})
        await db.vectors("v").set("v1", [1.0, 2.0])
        await db.sketch("s").add(b"member")
        await db.sketch("s").flush()
        await db.channel("c").publish("hello")


async def assert_modalities(db: AsyncBeaverDB) -> None:
    assert db.read_only is True
    assert await db.dict("sealed").get("first") == {"n": 1}
    assert await db.list("letters").get(0) == "a"
    assert await db.log("events").count() == 1
    assert await db.blob("files").get("one") == b"\x01\x02\x03"
    edge = await db.graph("g").get("a", "b", "edge")
    assert edge.target == "b"
    assert (await db.docs("d").get("doc")).body == {"title": "hello"}
    assert (await db.vectors("v").get("v1")).vector == [1.0, 2.0]
    assert await db.sketch("s").contains(b"member")
    assert await db.sketch("absent").count() == 0
    assert not await db.sketch("absent").contains(b"other")
    assert await db.channel("c").count() == 1

    assert await db.dict("locked", secret=SECRET).get("credential") == {"role": "admin"}
    with pytest.raises(CredentialError):
        await db.dict("locked", secret="wrong secret").get("credential")
    with pytest.raises(CredentialError):
        await db.dict("locked", secret="").get("credential")
    with pytest.raises(CredentialError):
        await db.dict("locked").get("credential")
    with pytest.raises(BeaverReadOnlyError):
        await db.dict("sealed", secret="would initialize metadata").get("first")

    events = db.log("events", indexed=["n"])
    rows = await events.range(where=[q("n") == 1])
    assert len(rows) == 1
    assert [index.field for index in await events.indexes()] == ["n"]
    assert (await events.explain([q("n") == 1])).estimated_rows == 1
    document = await events.dump()
    assert document["items"][0]["data"] == {"n": 1}
    # A named field with no declaration is a correct scan, not a write.
    plain = db.log("plain", indexed=["n"])
    assert len(await plain.range(where=[q("n") == 1])) == 1
    assert await plain.indexes() == []
    with pytest.raises(BeaverReadOnlyError):
        await plain.reindex(None)
    with pytest.raises(BeaverReadOnlyError):
        await db.vectors("v").calibrate(10, 8)


async def refuse_every_write(db: AsyncBeaverDB) -> None:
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
async def test_sealed_media_reads_in_both_modes_and_refuses_every_write(tmp_path):
    path = tmp_path / "sealed.db"
    await build(path)
    before = fingerprint(path)
    before_data = data_fingerprint(path)

    with sealed(path):
        async with AsyncBeaverDB(str(path), read_only=True, sealed=True) as db:
            await assert_modalities(db)
            await refuse_every_write(db)
        assert fingerprint(path) == before

        # A 0555 directory cannot accept the `-shm`/zero-length `-wal` that
        # SQLite's ordinary read-only connection maps. The default reports the
        # typed refusal and does not fall back to immutable.
        with pytest.raises(BeaverReadOnlyError):
            await AsyncBeaverDB(str(path), read_only=True).connect()

    # A 0444 database in a writable directory is still mutable media: SQLite
    # can map its coordination sidecar, so the default mode reads.
    os.chmod(path, 0o444)
    try:
        async with AsyncBeaverDB(str(path), read_only=True) as db:
            await assert_modalities(db)
            await refuse_every_write(db)
    finally:
        os.chmod(path, 0o644)
    assert data_fingerprint(path) == before_data
    assert sorted(name for name in data_fingerprint(path)) == ["sealed.db"]


@pytest.mark.asyncio
async def test_an_expired_ttl_is_absent_without_a_cleanup_write(tmp_path):
    path = tmp_path / "ttl.db"
    async with AsyncBeaverDB(str(path)) as db:
        await db.dict("ttl").set("short", "lived", ttl_seconds=0.05)
    await asyncio.sleep(0.15)
    before = data_fingerprint(path)

    async with AsyncBeaverDB(str(path), read_only=True) as db:
        with pytest.raises(KeyError):
            await db.dict("ttl").get("short")
        assert await db.dict("ttl").fetch("short", "default") == "default"

    assert data_fingerprint(path) == before


@pytest.mark.asyncio
async def test_a_writer_after_open_is_visible_and_a_read_transaction_is_stable(
    tmp_path,
):
    path = tmp_path / "after.db"
    await build(path)
    async with AsyncBeaverDB(str(path), read_only=True) as db:
        assert await db.dict("sealed").get("first") == {"n": 1}
        run_sql(
            path,
            "INSERT INTO __beaver_dicts__(dict_name, key, value, expires_at) "
            "VALUES ('sealed', 'second', '2', NULL)",
        )
        assert await db.dict("sealed").get("second") == 2

        async with db.transaction(write=False):
            assert await db.dict("sealed").get("second") == 2
            run_sql(
                path,
                "INSERT INTO __beaver_dicts__(dict_name, key, value, expires_at) "
                "VALUES ('sealed', 'third', '3', NULL)",
            )
            assert await db.dict("sealed").get("second") == 2
            with pytest.raises(KeyError):
                await db.dict("sealed").get("third")
        assert await db.dict("sealed").get("third") == 3


def hot_writer(path: Path) -> sqlite3.Connection:
    writer = sqlite3.connect(path, isolation_level=None)
    writer.execute("PRAGMA wal_autocheckpoint=0")
    writer.execute(
        "INSERT INTO __beaver_dicts__(dict_name, key, value, expires_at) "
        "VALUES ('sealed', 'second', '2', NULL)"
    )
    return writer


@pytest.mark.asyncio
async def test_a_hot_wal_from_an_open_writer_reads_at_every_checkpoint(tmp_path):
    path = tmp_path / "hot.db"
    await build(path)
    run_sql(path, "PRAGMA wal_checkpoint(TRUNCATE)")

    writer = hot_writer(path)
    try:
        assert (tmp_path / "hot.db-wal").stat().st_size > 0
        async with AsyncBeaverDB(str(path), read_only=True) as db:
            assert await db.dict("sealed").get("first") == {"n": 1}
            assert await db.dict("sealed").get("second") == 2

        for mode in ("FULL", "TRUNCATE"):
            writer.execute(f"PRAGMA wal_checkpoint({mode})")
            async with AsyncBeaverDB(str(path), read_only=True) as db:
                assert await db.dict("sealed").get("second") == 2
    finally:
        writer.close()


def build_25(path: Path) -> None:
    reference25.run(OPS, "readonly-build", path)


@needs_25
@pytest.mark.asyncio
async def test_a_25_archive_reads_read_only_without_modification(tmp_path):
    path = tmp_path / "beaver25.db"
    build_25(path)
    run_sql(path, "PRAGMA wal_checkpoint(TRUNCATE)")
    before = data_fingerprint(path)

    async with AsyncBeaverDB(str(path), read_only=True) as db:
        assert db.read_only is True
        assert await db.dict("legacy").get("k") == {"n": 1}
        assert await db.list("thread").get(0) == "first"
        assert await db.dict("accounts", secret=SECRET).get("ben") == {"role": "admin"}
        with pytest.raises(CredentialError):
            await db.dict("accounts", secret="wrong").get("ben")
        with pytest.raises(CredentialError):
            await db.dict("accounts").get("ben")
        seen = db.sketch("seen")
        assert await seen.count() >= 1
        assert await seen.contains(b'"member"')

    assert data_fingerprint(path) == before

    def payload(table):
        with sqlite3.connect(path) as raw:
            return raw.execute(
                f"SELECT data FROM {table} WHERE name='seen'"
            ).fetchone()[0]

    archived = payload("__beaver_sketches__")
    async with AsyncBeaverDB(path) as writer:
        live = writer.sketch("seen")
        assert await live.count() == 0
        await live.add("native")
    assert payload("__beaver_sketches_v2__") == archived
    async with AsyncBeaverDB(path, read_only=True) as db:
        assert await db.sketch("seen").contains("native")


@needs_25
@pytest.mark.asyncio
async def test_a_25_sketch_keeps_its_float64_geometry(tmp_path):
    path = tmp_path / "beaver25-precision.db"
    reference25.run(OPS, "sketch-precision-build", path)
    run_sql(path, "PRAGMA wal_checkpoint(TRUNCATE)")
    before = data_fingerprint(path)

    async with AsyncBeaverDB(str(path), read_only=True) as db:
        # Omitted options adopt the archived shape; the payload is read with
        # the float64 geometry 2.5 wrote, so membership is not off by a bit.
        seen = db.sketch("precision")
        assert await seen.count() >= 1
        assert await seen.contains(b'"precision-member"') is True
        stats = await seen.stats()
        assert stats["encoding"] == "legacy_json"
        assert stats["bloom"]["bits"] == 11_575_442

        exact = db.sketch(
            "precision",
            capacity=1_088_388,
            error_rate=0.006037231887142286,
        )
        assert await exact.contains(b'"precision-member"') is True

        wrong = db.sketch("precision", capacity=1_088_388, error_rate=0.006)
        with pytest.raises(ValueError, match="different options"):
            await wrong.contains(b'"precision-member"')

        canonical = db.sketch(
            "precision",
            capacity=1_088_388,
            error_rate=0.006037231887142286,
            encoding="json",
        )
        with pytest.raises(ValueError, match="different options"):
            await canonical.contains({"member": "precision"})

    assert data_fingerprint(path) == before


@needs_25
@pytest.mark.asyncio
async def test_a_25_archive_on_sealed_media_reads_without_modification(tmp_path):
    path = tmp_path / "beaver25-sealed.db"
    build_25(path)
    run_sql(path, "PRAGMA wal_checkpoint(TRUNCATE)")
    before = data_fingerprint(path)

    with sealed(path):
        async with AsyncBeaverDB(str(path), read_only=True, sealed=True) as db:
            assert await db.dict("legacy").get("k") == {"n": 1}
            assert await db.sketch("seen").contains(b'"member"')
        assert data_fingerprint(path) == before


@pytest.mark.asyncio
async def test_an_empty_or_ignored_journal_is_not_reported_as_recovery(tmp_path):
    path = tmp_path / "cold-journal.db"
    await build(path)
    before = data_fingerprint(path)
    journal = Path(f"{path}-journal")

    # Neither a zero-byte journal nor a stale zeroed one is a transaction that
    # needs recovery. On 0444/0555 media the real failure is SQLite's shared
    # snapshot, so the message must name that and not a journal rollback.
    for cold in (b"", bytes(512)):
        journal.write_bytes(cold)
        with sealed(path):
            with pytest.raises(BeaverReadOnlyError) as raised:
                await AsyncBeaverDB(str(path), read_only=True).connect()
        message = str(raised.value)
        assert "shared read snapshot" in message, message
        assert "hot -journal" not in message, message

    # A journal SQLite asks to roll back keeps its typed message.
    journal.write_bytes(b"hot")
    with sealed(path):
        with pytest.raises(BeaverReadOnlyError) as raised:
            await AsyncBeaverDB(str(path), read_only=True).connect()
    assert "hot -journal" in str(raised.value)

    journal.unlink()
    assert data_fingerprint(path) == before


@pytest.mark.asyncio
async def test_missing_file_is_not_found_and_memory_is_refused(tmp_path):
    with pytest.raises(FileNotFoundError):
        await AsyncBeaverDB(str(tmp_path / "missing.db"), read_only=True).connect()
    assert not (tmp_path / "missing.db").exists()
    with pytest.raises(ValueError):
        await AsyncBeaverDB(":memory:", read_only=True).connect()
    with pytest.raises(ValueError):
        AsyncBeaverDB(str(tmp_path / "x.db"), sealed=True)


@pytest.mark.asyncio
async def test_an_unusual_path_reads_and_a_wrong_sidecar_is_typed(tmp_path):
    odd = tmp_path / "odd % ? # space"
    odd.mkdir()
    path = odd / "desk %?#.db"
    await build(path)
    os.chmod(path, 0o444)
    try:
        async with AsyncBeaverDB(str(path), read_only=True) as db:
            assert await db.dict("sealed").get("first") == {"n": 1}
        async with AsyncBeaverDB(str(path), read_only=True, sealed=True) as db:
            assert await db.list("letters").get(0) == "a"
    finally:
        os.chmod(path, 0o644)

    bad = tmp_path / "wrong-sidecar.db"
    await build(bad)
    wal = tmp_path / "wrong-sidecar.db-wal"
    shm = tmp_path / "wrong-sidecar.db-shm"
    for sidecar in (wal, shm):
        if sidecar.exists():
            sidecar.unlink()
    wal.mkdir()
    with pytest.raises(BeaverReadOnlyError):
        await AsyncBeaverDB(str(bad), read_only=True).connect()


@pytest.mark.asyncio
async def test_partial_foreign_historical_and_legacy_schemas_are_refused(tmp_path):
    async def refused(path: Path, digest: dict[str, str]) -> None:
        with pytest.raises((BeaverIncompatibleSchemaError, BeaverReadOnlyError)):
            await AsyncBeaverDB(str(path), read_only=True).connect()
        assert data_fingerprint(path) == digest

    path = tmp_path / "partial.db"
    await build(path)
    run_sql(path, "DROP TABLE __beaver_edges__")
    await refused(path, data_fingerprint(path))

    path = tmp_path / "foreign.db"
    await build(path)
    run_sql(path, "ALTER TABLE __beaver_dicts__ ADD COLUMN extra TEXT")
    await refused(path, data_fingerprint(path))

    path = tmp_path / "version.db"
    await build(path)
    run_sql(path, "PRAGMA user_version=2")
    await refused(path, data_fingerprint(path))

    path = tmp_path / "legacy.db"
    await build(path)
    run_sql(path, "CREATE TABLE beaver_dicts (dict_name TEXT, key TEXT)")
    await refused(path, data_fingerprint(path))


@pytest.mark.asyncio
async def test_a_hot_journal_is_refused_without_mutation(tmp_path):
    path = tmp_path / "hot-journal.db"
    await build(path)
    Path(f"{path}-journal").write_bytes(b"hot")
    before = data_fingerprint(path)
    with pytest.raises(BeaverReadOnlyError):
        await AsyncBeaverDB(str(path), read_only=True).connect()
    assert data_fingerprint(path) == before
