"""Format checks against released 2.5 and the installed motor wheel."""

import hashlib
import json
import sqlite3
from contextlib import closing
from importlib.metadata import version
from pathlib import Path

import pytest

from beaver_spike import AsyncBeaverDB, BeaverIncompatibleSchemaError
from beaver_spike.migrate import recover_real_lists


def tables(path):
    with closing(sqlite3.connect(path)) as c:
        return {
            name
            for (name,) in c.execute(
                "SELECT name FROM sqlite_schema WHERE type='table'"
            )
        }


def lsh_rows(path):
    with closing(sqlite3.connect(path)) as c:
        return (
            c.execute(
                "SELECT * FROM __beaver_lsh_config__ ORDER BY collection"
            ).fetchall(),
            c.execute(
                "SELECT * FROM __beaver_lsh_index__ ORDER BY collection, bucket_id, item_id"
            ).fetchall(),
        )


@pytest.mark.asyncio
async def test_released_25_vector_round_trips(tmp_path):
    beaver = pytest.importorskip("beaver")
    assert version("beaver-db") == "2.5.0"
    assert "site-packages" in beaver.__file__, beaver.__file__
    path = tmp_path / "vectors.db"
    vector = [1.0, 0.0, 0.0]
    async with AsyncBeaverDB(path) as db:
        native = db.vectors("native")
        await native.set("motor", vector)
        assert (await native.stats())["legacy_lsh"] is False
    before = tables(path)
    with closing(sqlite3.connect(path)) as c:
        assert c.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone() == (0, 0, 0)
    async with beaver.AsyncBeaverDB(str(path), read_only=True) as db:
        assert (await db.vectors("native").near(vector, method="exact"))[
            0
        ].id == "motor"
    assert tables(path) == before
    async with beaver.AsyncBeaverDB(str(path)) as db:
        assert (await db.vectors("native").near(vector))[0].id == "motor"
        await db.vectors("legacy").set("released", vector)
        assert (await db.vectors("legacy").near(vector, method="lsh"))[
            0
        ].id == "released"
    after = tables(path)
    added = sorted(after - before)
    assert added == [
        "__beaver_lsh_config__",
        "__beaver_lsh_index__",
        "__beaver_manager_versions__",
    ]
    assert not before - after
    print(
        json.dumps(
            {
                "sqlite": sqlite3.sqlite_version,
                "beaver": version("beaver-db"),
                "before": len(before),
                "after": len(after),
                "added": added,
            },
            sort_keys=True,
        )
    )
    original = lsh_rows(path)
    assert [row[0] for row in original[0]] == ["legacy"]
    assert [row[2] for row in original[1]] == ["released"]
    async with AsyncBeaverDB(path) as db:
        native, legacy = db.vectors("native"), db.vectors("legacy")
        assert (await native.stats())["legacy_lsh"] is False
        assert (await legacy.stats())["legacy_lsh"] is True
        assert (await db.vectors("absent").stats())["legacy_lsh"] is False
        for collection, item in [(native, "motor"), (legacy, "released")]:
            hits, _ = await collection.near(vector, k=1)
            assert [hit.id for hit in hits] == [item]
    assert lsh_rows(path) == original
    with closing(sqlite3.connect(path)) as c:
        assert c.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone() == (0, 0, 0)
    async with beaver.AsyncBeaverDB(str(path)) as db:
        assert (await db.vectors("legacy").near(vector, method="lsh"))[
            0
        ].id == "released"
    async with beaver.AsyncBeaverDB(str(path), read_only=True) as db:
        assert (await db.vectors("legacy").near(vector, method="exact"))[
            0
        ].id == "released"
        assert (await db.vectors("native").near(vector, method="exact"))[
            0
        ].id == "motor"
    assert lsh_rows(path) == original


@pytest.mark.asyncio
@pytest.mark.parametrize("data", [False, True])
async def test_recover_released_real_lists(tmp_path, data):
    source, destination = tmp_path / "historic.db", tmp_path / "recovered.db"
    fixture = Path(__file__).with_name("fixtures") / "beaver-2.0rc3.sql"
    with closing(sqlite3.connect(source)) as c, c:
        c.executescript(fixture.read_text())
        c.executescript(
            """
            INSERT INTO __beaver_dicts__ VALUES ('settings', 'mode', '"released"', NULL);
            CREATE TABLE application(id INTEGER PRIMARY KEY, payload BLOB);
            INSERT INTO application VALUES (42, x'0012');
            CREATE VIEW application_view AS SELECT payload FROM application;
        """
        )
        if data:
            c.execute(
                "INSERT INTO __beaver_lists__ VALUES ('a', 1.25, '2'), ('a', -2, '1'), ('b', -2, '3')"
            )
    digest = hashlib.sha256(source.read_bytes()).digest()
    for read_only in (True, False):
        with pytest.raises(BeaverIncompatibleSchemaError, match="recover_real_lists"):
            async with AsyncBeaverDB(source, read_only=read_only):
                pytest.fail("opened a REAL-key list table")
    assert hashlib.sha256(source.read_bytes()).digest() == digest
    assert recover_real_lists(source, destination) == (3 if data else 0)
    assert hashlib.sha256(source.read_bytes()).digest() == digest
    with pytest.raises(FileExistsError):
        recover_real_lists(source, destination)
    assert tables(source) == tables(destination)
    with closing(sqlite3.connect(destination)) as c:
        assert c.execute("SELECT payload FROM application_view").fetchone() == (
            b"\x00\x12",
        )
    async with AsyncBeaverDB(destination) as db:
        assert await db.dict("settings").get("mode") == "released"
        assert [item async for item in db.list("a")] == ([1, 2] if data else [])
        assert [item async for item in db.list("b")] == ([3] if data else [])


@pytest.mark.parametrize(
    "definition",
    [
        "CREATE TABLE __beaver_lists__(item_order REAL)",
        "CREATE TABLE __beaver_lists__(list_name TEXT, item_order REAL, item_value TEXT)",
        "CREATE TABLE application(payload TEXT)",
    ],
)
def test_recovery_refuses_partial_and_foreign_input(tmp_path, definition):
    source, destination = tmp_path / "foreign.db", tmp_path / "recovered.db"
    with closing(sqlite3.connect(source)) as c:
        c.execute(definition)
    digest = hashlib.sha256(source.read_bytes()).digest()
    with pytest.raises(
        BeaverIncompatibleSchemaError, match="export with the original application"
    ):
        recover_real_lists(source, destination)
    assert hashlib.sha256(source.read_bytes()).digest() == digest
    assert not destination.exists()
