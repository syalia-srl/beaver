"""Bounded raw SQL through the installed 3.0 wheel (issue #98)."""

import asyncio
import contextlib
import hashlib
import json
import os
import sqlite3
from pathlib import Path

import pytest

import reference25

from beaver import (
    AsyncBeaverConnection,
    AsyncBeaverCursor,
    AsyncBeaverDB,
    BeaverReadOnlyError,
    Row,
    SessionClosedError,
    SqlSpoolLimitError,
)

OPS = Path(__file__).with_name("released25_ops.py")


def released(*arguments):
    return json.loads(reference25.run(OPS, *arguments))


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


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
async def test_connection_round_trips_values_and_cursor_lifecycle(tmp_path):
    async with AsyncBeaverDB(str(tmp_path / "app.db")) as db:
        connection = db.connection
        assert isinstance(connection, AsyncBeaverConnection)
        assert connection is db.connection
        assert db.dict("managed").connection is connection

        await connection.executescript(
            """
            CREATE TABLE app(
                id INTEGER PRIMARY KEY,
                label TEXT,
                amount REAL,
                note TEXT,
                data BLOB
            );
            """
        )
        cursor = await connection.execute(
            "INSERT INTO app(label, amount, note, data) VALUES (?, ?, ?, ?)",
            ("one", 1.5, None, b"\x00\x01\xff"),
        )
        assert isinstance(cursor, AsyncBeaverCursor)
        assert cursor.rowcount == 1
        assert cursor.lastrowid == 1
        assert cursor.description is None

        cursor = await connection.execute(
            "SELECT id, label, amount, note, data FROM app"
        )
        async with cursor:
            row = await cursor.fetchone()
            assert isinstance(row, Row)
            assert row[0] == 1
            assert row["label"] == "one"
            assert row[2] == 1.5
            assert row[3] is None
            assert row["data"] == b"\x00\x01\xff"
            assert cursor.description[0][0] == "id"
            assert await cursor.fetchone() is None
        with pytest.raises(sqlite3.ProgrammingError):
            await cursor.fetchone()

        # A callable row factory gets the cursor and the tuple.
        connection.row_factory = lambda current, values: {
            column[0]: value for column, value in zip(current.description, values)
        }
        cursor = await connection.execute("SELECT id, label, data FROM app")
        async with cursor:
            assert await cursor.fetchone() == {
                "id": 1,
                "label": "one",
                "data": b"\x00\x01\xff",
            }

        connection.row_factory = None
        cursor = await connection.execute("SELECT id, label, data FROM app")
        assert await cursor.fetchone() == (1, "one", b"\x00\x01\xff")

        connection.row_factory = sqlite3.Row
        await connection.executemany(
            "INSERT INTO app(label, amount, note, data) VALUES (:label, :amount, :note, :data)",
            [
                {"label": "two", "amount": 2, "note": "n", "data": b""},
                {"label": "three", "amount": 3, "note": None, "data": b"x"},
            ],
        )
        cursor = await connection.execute("SELECT label, amount FROM app ORDER BY id")
        assert await cursor.fetchmany(1) == [Row(("label", "amount"), ("one", 1.5))]
        assert [row["label"] for row in await cursor.fetchall()] == ["two", "three"]

        rows = [
            row
            async for row in await connection.execute(
                "SELECT label FROM app ORDER BY id"
            )
        ]
        assert [row["label"] for row in rows] == ["one", "two", "three"]

        await connection.execute(
            "INSERT INTO app(label, amount, note, data) VALUES (?, ?, ?, ?)",
            ("four", 4.0, "z", None),
        )
        assert (await connection.execute("SELECT count(*) FROM app")).rowcount == -1
        count = await connection.execute("SELECT count(*) FROM app")
        assert await count.fetchone() == (4,)

        with pytest.raises(ValueError):
            await connection.execute("SELECT 1; SELECT 2")

        await connection.commit()
        await connection.rollback()

        view = db.connection
        await view.close()
        with pytest.raises(SessionClosedError):
            await view.execute("SELECT 1")
        assert db.connection is not view
        assert (await db.connection.execute("SELECT count(*) FROM app")).rowcount == -1


@pytest.mark.asyncio
async def test_managed_transaction_nesting_rollback_and_script_commit_avoidance(
    tmp_path,
):
    async with AsyncBeaverDB(str(tmp_path / "app.db")) as db:
        connection = db.connection
        await connection.executescript("CREATE TABLE app(value TEXT)")

        with pytest.raises(RuntimeError):
            async with db.transaction():
                await connection.execute("INSERT INTO app(value) VALUES (?)", ("one",))
                await connection.commit()
        assert (
            await (await connection.execute("SELECT count(*) FROM app")).fetchone()
        )[0] == 0

        with pytest.raises(RuntimeError):
            async with db.transaction():
                await connection.executescript(
                    "INSERT INTO app(value) VALUES ('a');"
                    "INSERT INTO app(value) VALUES ('b');"
                )
                raise RuntimeError("rollback both statements")
        assert (
            await (await connection.execute("SELECT count(*) FROM app")).fetchone()
        )[0] == 0

        async with db.transaction():
            await connection.execute("INSERT INTO app(value) VALUES ('kept')")
            await db.dict("managed").set("key", {"value": 1})
        assert (
            await (await connection.execute("SELECT count(*) FROM app")).fetchone()
        )[0] == 1
        assert await db.dict("managed").get("key") == {"value": 1}

        with pytest.raises(RuntimeError):
            async with db.transaction():
                await connection.execute("INSERT INTO app(value) VALUES ('outer')")
                async with db.transaction():
                    await connection.execute("INSERT INTO app(value) VALUES ('inner')")
                raise RuntimeError("root rollback")
        assert (
            await (await connection.execute("SELECT count(*) FROM app")).fetchone()
        )[0] == 1

        with pytest.raises(PermissionError):
            async with db.transaction():
                await connection.executescript(
                    "COMMIT; INSERT INTO app(value) VALUES ('x')"
                )

        with pytest.raises(PermissionError):
            await connection.execute("BEGIN")
        with pytest.raises(PermissionError):
            await connection.execute("ATTACH ':memory:' AS other")
        with pytest.raises(PermissionError):
            await connection.execute("PRAGMA journal_mode = DELETE")
        with pytest.raises(PermissionError):
            await connection.execute("DELETE FROM __beaver_dicts__")
        assert (
            len(await (await connection.execute("PRAGMA table_info(app)")).fetchall())
            == 1
        )


@pytest.mark.asyncio
async def test_cancelled_transaction_rolls_back_raw_writes(tmp_path):
    async with AsyncBeaverDB(str(tmp_path / "app.db")) as db:
        connection = db.connection
        await connection.executescript("CREATE TABLE app(value TEXT)")
        started = asyncio.Event()

        async def run():
            async with db.transaction():
                await connection.execute("INSERT INTO app(value) VALUES ('cancel')")
                started.set()
                await asyncio.sleep(60)

        task = asyncio.create_task(run())
        await started.wait()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        count = await connection.execute("SELECT count(*) FROM app")
        assert await count.fetchone() == (0,)


@pytest.mark.asyncio
async def test_raw_sql_serializes_with_a_live_transaction(tmp_path):
    async with AsyncBeaverDB(str(tmp_path / "app.db")) as db:
        connection = db.connection
        await connection.executescript("CREATE TABLE app(value TEXT)")
        async with db.transaction():
            await connection.execute("INSERT INTO app(value) VALUES ('inside')")
            other = asyncio.create_task(
                db.connection.execute("INSERT INTO app(value) VALUES ('after')")
            )
            await asyncio.sleep(0.05)
            assert not other.done()
        await other
        count = await connection.execute("SELECT count(*) FROM app")
        assert await count.fetchone() == (2,)


@pytest.mark.asyncio
async def test_live_writer_read_only_and_sealed_application_tables(tmp_path):
    path = tmp_path / "app.db"
    writer = AsyncBeaverDB(str(path))
    await writer.connect()
    connection = writer.connection
    await connection.executescript(
        "CREATE TABLE app(id INTEGER PRIMARY KEY, value BLOB, note TEXT)"
    )
    await connection.execute(
        "INSERT INTO app(value, note) VALUES (?, ?)", (b"\x01\x02", None)
    )

    reader = AsyncBeaverDB(str(path), read_only=True)
    await reader.connect()
    cursor = await reader.connection.execute("SELECT value, note FROM app")
    assert await cursor.fetchone() == (b"\x01\x02", None)
    await connection.execute(
        "INSERT INTO app(value, note) VALUES (?, ?)", (b"\x03", "later")
    )
    cursor = await reader.connection.execute("SELECT count(*) FROM app")
    assert await cursor.fetchone() == (2,)
    with pytest.raises(BeaverReadOnlyError):
        await reader.connection.execute(
            "INSERT INTO app(value, note) VALUES (?, ?)", (b"\x04", None)
        )
    with pytest.raises(BeaverReadOnlyError):
        await reader.connection.executescript(
            "INSERT INTO app(value, note) VALUES (NULL, 'script');"
        )
    await reader.close()

    # A separate SQLite writer is visible to the raw view, and a raw write is
    # visible to a separate SQLite reader after autocommit.
    external = sqlite3.connect(path)
    external.execute(
        "INSERT INTO app(value, note) VALUES (?, ?)", (b"\x05", "external")
    )
    external.commit()
    cursor = await connection.execute("SELECT count(*) FROM app")
    assert await cursor.fetchone() == (3,)
    await connection.execute(
        "INSERT INTO app(value, note) VALUES (?, ?)", (b"\x06", "raw")
    )
    assert external.execute("SELECT count(*) FROM app").fetchone() == (4,)
    external.close()
    await cursor.close()
    checkpoint = await writer.checkpoint("truncate")
    assert not checkpoint.busy and checkpoint.log_frames == 0
    await writer.close()

    before = digest(path)
    with sealed(path):
        proxy = AsyncBeaverDB(str(path), read_only=True, sealed=True)
        await proxy.connect()
        cursor = await proxy.connection.execute("SELECT count(*) FROM app")
        assert await cursor.fetchone() == (4,)
        with pytest.raises(BeaverReadOnlyError):
            await proxy.connection.execute(
                "INSERT INTO app(value, note) VALUES (?, ?)", (b"\x07", None)
            )
        await proxy.close()
    assert digest(path) == before


@pytest.mark.asyncio
async def test_closing_the_database_closes_old_views_and_cursors(tmp_path):
    db = AsyncBeaverDB(str(tmp_path / "app.db"))
    await db.connect()
    connection = db.connection
    await connection.executescript("CREATE TABLE app(value INTEGER)")
    cursor = await connection.execute("SELECT 1")
    await db.close()
    with pytest.raises(SessionClosedError):
        await connection.execute("SELECT 1")
    with pytest.raises(SessionClosedError):
        await cursor.fetchone()

    await db.connect()
    assert (await db.connection.execute("SELECT 1")).rowcount == -1
    await db.close()


@pytest.mark.asyncio
async def test_parameter_errors_are_typed(tmp_path):
    async with AsyncBeaverDB(str(tmp_path / "app.db")) as db:
        connection = db.connection
        await connection.executescript("CREATE TABLE app(value TEXT)")
        with pytest.raises(TypeError):
            await connection.execute("SELECT ?", object())
        with pytest.raises(TypeError):
            await connection.execute("SELECT ?", "not a sequence")
        with pytest.raises(ValueError):
            await connection.execute("SELECT ?1, ?2", (1,))
        with pytest.raises(ValueError):
            await connection.execute("SELECT :name", {"other": 1})
        with pytest.raises(TypeError):
            connection.row_factory = object()
        cursor = await connection.execute("SELECT 1")
        assert cursor.arraysize == 1
        cursor.arraysize = 2
        assert len(await cursor.fetchmany()) == 1
        assert await cursor.fetchmany() == []


@pytest.mark.asyncio
@pytest.mark.parametrize("release", [False, True], ids=["wheel", "released-2.5"])
async def test_released_raw_sql_consumer_pattern(tmp_path, release):
    if release:
        if reference25.interpreter() is None:
            pytest.skip("needs an interpreter with beaver-db==2.5.0")
        assert released("sql-consumer", tmp_path / "consumer.db")["ok"] is True
        return
    factory = AsyncBeaverDB
    async with factory(str(tmp_path / "consumer.db")) as db:
        conn = db.connection
        async with conn.executescript("create table app(key text, value blob)") as cur:
            assert cur.rowcount == -1
        async with conn.executemany(
            "insert into app values (?, ?)", [("a", b"b")]
        ) as cur:
            assert cur.rowcount == 1
        await conn.commit()
        await conn.rollback()
        async with conn.cursor() as cur:
            await cur.execute("select key as Key, value from app")
            row = await cur.fetchone()
            assert row["KEY"] == "a"
            assert row["value"] == b"b"
        async with conn.execute("select count(*) from app") as cur:
            assert tuple(await cur.fetchone()) == (1,)


SLOW = """WITH RECURSIVE n(i) AS (
    VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < 1000000000
) SELECT sum(i) FROM n"""
STREAM = """WITH RECURSIVE n(i) AS (
    VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < 1000000000
) SELECT i FROM n"""


@pytest.mark.asyncio
async def test_fetch_is_incremental_and_cancellation_releases_the_lease(tmp_path):
    async with AsyncBeaverDB(str(tmp_path / "stream.db")) as db:
        conn = db.connection
        async with asyncio.timeout(2):
            async with conn.execute(STREAM) as cursor:
                assert tuple(await cursor.fetchone()) == (1,)
                assert len(await cursor.fetchmany(100)) == 100
                # A partially consumed cursor does not retain the engine lease.
                async with conn.execute("select 42") as other:
                    assert tuple(await other.fetchone()) == (42,)
        query = asyncio.create_task(conn.execute(SLOW))
        await asyncio.sleep(0.05)
        assert not query.done()
        query.cancel()
        with pytest.raises(asyncio.CancelledError):
            await query
        async with asyncio.timeout(2):
            async with conn.execute("select 42") as cursor:
                assert tuple(await cursor.fetchone()) == (42,)


@pytest.mark.asyncio
async def test_close_interrupts_fetch_and_finalizes_returning_cursor(tmp_path):
    async with AsyncBeaverDB(str(tmp_path / "close.db")) as db:
        conn = db.connection
        await conn.execute("create table app(value)")
        async with db.transaction():
            returning = await conn.execute("insert into app values (1) returning value")
            assert returning.rowcount == -1
        async with conn.execute("select * from app") as cursor:
            assert tuple(await cursor.fetchone()) == (1,)
        cursor = await conn.execute(
            "select 1 union all select 2 union all select (" + SLOW + ")"
        )
        assert tuple(await cursor.fetchone()) == (1,)
        pending = asyncio.create_task(cursor.fetchone())
        await asyncio.sleep(0.05)
        assert not pending.done()
        async with asyncio.timeout(2):
            await cursor.close()
            with pytest.raises((RuntimeError, ValueError, sqlite3.ProgrammingError)):
                await pending
            async with conn.execute("select 42") as other:
                assert tuple(await other.fetchone()) == (42,)


@pytest.mark.asyncio
async def test_live_returning_cursor_allows_reentrant_manager_writes(tmp_path):
    path = tmp_path / "app.db"
    async with AsyncBeaverDB(str(path)) as db:
        connection = db.connection
        manager = db.dict("managed")
        await connection.execute("CREATE TABLE app(id INTEGER PRIMARY KEY)")
        async with db.transaction():
            returning = await connection.execute(
                """
                WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<130)
                INSERT INTO app SELECT i FROM n RETURNING id
            """
            )
            assert tuple(await returning.fetchone()) == (1,)
            async with db.transaction():
                await manager.set("during", True)
            assert returning.rowcount == -1
            assert [row[0] for row in await returning.fetchall()] == list(range(2, 131))
            assert returning.rowcount == 130
            await returning.close()
            returning = await connection.execute(
                "INSERT INTO app VALUES (131) RETURNING id"
            )
            await manager.set("before-close", True)
            await returning.close()
        assert await manager.get("during") is True
        assert await manager.get("before-close") is True
        with contextlib.closing(sqlite3.connect(path)) as reader:
            assert reader.execute("SELECT id FROM app ORDER BY id").fetchall() == [
                (n,) for n in range(1, 132)
            ]


@pytest.mark.asyncio
async def test_interrupted_insert_preserves_timeout_and_rolls_back(tmp_path):
    async with AsyncBeaverDB(str(tmp_path / "app.db")) as db:
        connection = db.connection
        await connection.execute("CREATE TABLE app(id INTEGER PRIMARY KEY)")
        with pytest.raises(TimeoutError) as timeout:
            async with db.transaction():
                await db.dict("managed").set("rolled-back", True)
                await connection.execute("INSERT INTO app VALUES (-1)")
                async with asyncio.timeout(0.1):
                    await connection.execute(
                        """
                        WITH RECURSIVE n(i) AS (
                            VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1000000000
                        ) INSERT INTO app SELECT i FROM n
                    """
                    )
        assert type(timeout.value) is TimeoutError
        # OR ROLLBACK exercises the same already-ended SQLite transaction
        # path independently of whether cancellation reached an active VM.
        with pytest.raises(Exception, match="UNIQUE constraint failed"):
            async with db.transaction():
                await connection.execute("INSERT INTO app VALUES (2)")
                await connection.execute("INSERT OR ROLLBACK INTO app VALUES (2)")
        assert not await db.dict("managed").contains("rolled-back")
        await connection.execute("INSERT INTO app VALUES (1)")
        async with connection.execute("SELECT id FROM app") as cursor:
            assert [tuple(row) for row in await cursor.fetchall()] == [(1,)]


@pytest.mark.asyncio
async def test_executemany_stops_at_failure_and_keeps_autocommit_prefix(tmp_path):
    path = tmp_path / "app.db"
    async with AsyncBeaverDB(str(path)) as db:
        connection = db.connection
        await connection.execute("CREATE TABLE app(id INTEGER PRIMARY KEY)")
        failure = RuntimeError("parameter source failed")

        def parameters(value):
            yield (value,)
            raise failure

        with pytest.raises(RuntimeError) as caught:
            await connection.executemany("INSERT INTO app VALUES (?)", parameters(1))
        assert caught.value is failure
        with pytest.raises(RuntimeError) as caught:
            async with db.transaction():
                await connection.executemany(
                    "INSERT INTO app VALUES (?)", parameters(2)
                )
        assert caught.value is failure

        def duplicate():
            yield (3,)
            yield (3,)
            pytest.fail("executemany consumed past the failed statement")

        with pytest.raises(Exception, match="UNIQUE constraint failed"):
            await connection.executemany("INSERT INTO app VALUES (?)", duplicate())
        with contextlib.closing(sqlite3.connect(path)) as reader:
            assert reader.execute("SELECT id FROM app ORDER BY id").fetchall() == [
                (1,),
                (3,),
            ]


@pytest.mark.asyncio
async def test_cancel_fetch_waiting_for_lease_closes_retained_cursor(tmp_path):
    async with AsyncBeaverDB(str(tmp_path / "cancel-spool.db")) as db:
        conn = db.connection
        await conn.executescript("CREATE TABLE app(id)")
        cursor = await conn.execute("INSERT INTO app VALUES (1), (2) RETURNING id")
        async with db.transaction():
            reading = asyncio.create_task(cursor.fetchall())
            await asyncio.sleep(0)
            assert not reading.done()
            reading.cancel()
            with pytest.raises(asyncio.CancelledError):
                await asyncio.wait_for(reading, 2)
            with pytest.raises(sqlite3.ProgrammingError, match="closed cursor"):
                await cursor.fetchone()
        async with conn.execute("SELECT id FROM app ORDER BY id") as current:
            assert [tuple(row) for row in await current.fetchall()] == [(1,), (2,)]


@pytest.mark.asyncio
async def test_returning_with_external_internal_lease(tmp_path):
    path = tmp_path / "external-lease.db"
    name = "__internal_lock__dict__managed"
    async with AsyncBeaverDB(path) as db, AsyncBeaverDB(path) as peer:
        conn = db.dict("managed").connection
        await conn.executescript("CREATE TABLE app(id INTEGER PRIMARY KEY)")
        manager = db.dict("managed")
        async with peer.lock(name):
            with pytest.raises(ValueError, match="cannot wait for a lock inside"):
                async with db.transaction():
                    cursor = await conn.execute(
                        "INSERT INTO app VALUES (1), (2) RETURNING id"
                    )
                    try:
                        await manager.set("conflict", True)
                    except ValueError:
                        assert [tuple(row) for row in await cursor.fetchall()] == [
                            (1,),
                            (2,),
                        ]
                        raise
            assert not await manager.contains("conflict")
            assert await (await conn.execute("SELECT id FROM app")).fetchall() == []
            cursor = await conn.execute("INSERT INTO app VALUES (3), (4) RETURNING id")
            assert await manager.fetch("missing", 42) == 42
            mutation = asyncio.create_task(manager.set("queued", True))
            async with asyncio.timeout(2):
                while True:
                    with contextlib.closing(sqlite3.connect(path)) as other:
                        count = other.execute(
                            "SELECT count(*) FROM __beaver_lock_waiters__ WHERE lock_name=?",
                            (name,),
                        ).fetchone()[0]
                    if count == 2:
                        break
                    assert not mutation.done()
                    await asyncio.sleep(0.005)
            assert [tuple(row) for row in await cursor.fetchall()] == [(3,), (4,)]
        await asyncio.wait_for(mutation, 2)
        assert await manager.get("queued") is True

        async def batch_write():
            async with manager.batched() as batch:
                batch["first"] = 1
                batch["second"] = 2

        async with peer.lock(name):
            mutation = asyncio.create_task(batch_write())
            async with asyncio.timeout(2):
                while True:
                    with contextlib.closing(sqlite3.connect(path)) as other:
                        count = other.execute(
                            "SELECT count(*) FROM __beaver_lock_waiters__ WHERE lock_name=?",
                            (name,),
                        ).fetchone()[0]
                    if count == 2:
                        break
                    assert not mutation.done()
                    await asyncio.sleep(0.005)
            assert not await manager.contains("first")
            assert not await manager.contains("second")
        await asyncio.wait_for(mutation, 2)
        assert await manager.get("first") == 1
        assert await manager.get("second") == 2


@pytest.mark.asyncio
@pytest.mark.parametrize("exit_mode", ["timeout", "manager-error", "handled"])
@pytest.mark.parametrize(
    "direct", [False, True], ids=["execute-context", "direct-cursor"]
)
async def test_returning_context_exit_after_manager_drain_failure(
    tmp_path, exit_mode, direct
):
    async with AsyncBeaverDB(tmp_path / "drain.db") as db:
        conn = db.connection
        manager = db.dict("managed")
        await conn.execute("CREATE TABLE app(id INTEGER PRIMARY KEY)")
        statement = """
            INSERT INTO app VALUES (1), (2)
            RETURNING CASE id WHEN 1 THEN 'ok' ELSE CAST(X'FF' AS TEXT) END
        """
        timeout = TimeoutError("body timed out")
        manager_error = None

        async def fail_drain():
            nonlocal manager_error
            try:
                await manager.set("drain", True)
            except ValueError as error:
                assert "UTF-8" in str(error)
                manager_error = error
                if exit_mode == "manager-error":
                    raise
            else:
                pytest.fail("the manager write did not fail while draining")
            if exit_mode == "timeout":
                raise timeout

        expected = TimeoutError if exit_mode == "timeout" else ValueError
        with pytest.raises(expected) as caught:
            async with db.transaction():
                await manager.set("roll-back", True)
                if direct:
                    cursor = await conn.execute(statement)
                    async with cursor:
                        await fail_drain()
                else:
                    async with conn.execute(statement):
                        await fail_drain()

        if exit_mode == "handled":
            assert caught.value is not manager_error
            assert "UTF-8" in str(caught.value)
        else:
            assert caught.value is (
                timeout if exit_mode == "timeout" else manager_error
            )
            assert any(
                note.startswith("SQL cursor close also failed:") and "UTF-8" in note
                for note in caught.value.__notes__
            )
        assert not await manager.contains("roll-back")
        assert not await manager.contains("drain")
        async with conn.execute("SELECT id FROM app") as cursor:
            assert await cursor.fetchall() == []
        async with conn.execute(
            "INSERT INTO app VALUES (3), (4) RETURNING id"
        ) as cursor:
            assert tuple(await cursor.fetchone()) == (3,)
        with pytest.raises(sqlite3.ProgrammingError, match="closed cursor"):
            await cursor.fetchone()
        async with conn.execute("SELECT id FROM app ORDER BY id") as cursor:
            assert [tuple(row) for row in await cursor.fetchall()] == [(3,), (4,)]


@pytest.mark.asyncio
async def test_execute_context_honors_cursor_exit_suppression(tmp_path, monkeypatch):
    failure = TimeoutError("body timed out")

    async def suppress(cursor, exc_type, exc, traceback):
        assert exc_type is TimeoutError
        assert exc is failure
        assert traceback is failure.__traceback__
        await cursor.close()
        return True

    monkeypatch.setattr(AsyncBeaverCursor, "__aexit__", suppress)
    async with AsyncBeaverDB(tmp_path / "suppression.db") as db:
        conn = db.connection
        async with conn.execute("SELECT 1") as cursor:
            raise failure
        with pytest.raises(sqlite3.ProgrammingError, match="closed cursor"):
            await cursor.fetchone()


@pytest.mark.asyncio
async def test_native_sql_spool_quotas_and_plain_reads(tmp_path):
    async with AsyncBeaverDB(tmp_path / "native-quota.db") as db:
        conn = db.connection
        manager = db.dict("spool")
        await conn.executescript("CREATE TABLE app(id)")
        # Each BLOB contributes nine encoding bytes to the actual spool.
        full = await conn.execute(
            """
            WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<256)
            INSERT INTO app SELECT i FROM n RETURNING zeroblob(1048567)
        """
        )
        await manager.set("full", True)
        overflow = await conn.execute("INSERT INTO app VALUES (0) RETURNING NULL")
        with pytest.raises(SqlSpoolLimitError, match="aggregate encoded bytes"):
            await manager.set("overflow", True)
        with pytest.raises(SqlSpoolLimitError, match="aggregate encoded bytes"):
            await overflow.close()
        await full.close()
        readers = [await conn.execute("SELECT 1") for _ in range(20)]
        live = []
        for i in range(16):
            live.append(await conn.execute("INSERT INTO app VALUES (0) RETURNING id"))
            await manager.set("slots", i)
        extra = await conn.execute("INSERT INTO app VALUES (0) RETURNING id")
        with pytest.raises(SqlSpoolLimitError, match="16 live files"):
            await manager.set("extra", True)
        with pytest.raises(SqlSpoolLimitError, match="16 live files"):
            await extra.close()
        assert {tuple(await reader.fetchone()) for reader in readers} == {(1,)}
        await live.pop().close()
        replacement = await conn.execute("INSERT INTO app VALUES (0) RETURNING id")
        await manager.set("replacement", True)
        assert tuple(await replacement.fetchone()) == (0,)
        await asyncio.gather(*(cursor.close() for cursor in (*live, *readers)))
