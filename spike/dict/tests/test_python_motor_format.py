"""Format checks against released 2.5 and the installed motor wheel."""

import hashlib
import json
import os
import signal
import sqlite3
import subprocess
import sys
import time
from contextlib import closing
from importlib.metadata import version
from pathlib import Path

import pytest

from beaver_spike import (
    AsyncBeaverDB,
    BeaverIncompatibleSchemaError,
    BeaverReadOnlyError,
)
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
async def test_released_lsh_writes_refused_without_losing_candidates(tmp_path):
    beaver = pytest.importorskip("beaver")
    assert version("beaver-db") == "2.5.0"
    path = tmp_path / "mixed.db"
    from pydantic import BaseModel

    class Metadata(BaseModel):
        label: str

    query = [1.0, -0.0, 0.0]
    async with beaver.AsyncBeaverDB(str(path)) as db:
        await db.vectors("shared", Metadata).set("a", query, Metadata(label="first"))

    projection = lsh_rows(path)
    async with AsyncBeaverDB(path) as db:
        shared = db.vectors("shared")
        for change in (
            lambda: shared.set("b", query),
            lambda: shared.set("a", [0.0, 1.0, 0.0]),
            lambda: shared.delete("a"),
            shared.clear,
        ):
            with pytest.raises(
                BeaverIncompatibleSchemaError, match="2.5 LSH projection"
            ):
                await change()
        hits, _ = await shared.near(query, k=10, exact=True)
        assert [hit.id for hit in hits] == ["a"]
        await db.vectors("native-only").set("motor", query)
    assert lsh_rows(path) == projection

    # All opens use this process, including the released writer between reads.
    async with beaver.AsyncBeaverDB(str(path)) as db:
        shared = db.vectors("shared", Metadata)
        await shared.set("b", query, Metadata(label="second"))
        for method in ("exact", "lsh"):
            assert {
                hit.id for hit in await shared.near(query, k=10, method=method)
            } == {
                "a",
                "b",
            }
        assert (await db.vectors("native-only").near(query, method="exact"))[
            0
        ].id == "motor"
    async with AsyncBeaverDB(path) as db:
        hits, _ = await db.vectors("shared").near(query, k=10, exact=True)
        assert {hit.id for hit in hits} == {"a", "b"}

    projection = lsh_rows(path)
    copy = tmp_path / "native-copy.db"
    copy.touch(exist_ok=False)
    async with AsyncBeaverDB(copy):
        pass
    select = (
        "SELECT collection, item_id, vector, metadata FROM __beaver_vectors__ "
        "WHERE collection = ? ORDER BY item_id"
    )
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as source:
        original = source.execute(select, ("shared",)).fetchall()
    with closing(sqlite3.connect(copy)) as target, target:
        target.executemany(
            "INSERT INTO __beaver_vectors__ (collection, item_id, vector, metadata) "
            "VALUES (?, ?, ?, ?)",
            original,
        )
        assert target.execute(select, ("shared",)).fetchall() == original
    assert [row[1] for row in original] == ["a", "b"]
    assert [json.loads(row[3]) for row in original] == [
        {"label": "first"},
        {"label": "second"},
    ]
    async with AsyncBeaverDB(copy) as db:
        shared = db.vectors("shared")
        assert not (await shared.stats())["legacy_lsh"]
        await shared.set("c", [0.0, 1.0, 0.0])
        hits, _ = await shared.near(query, k=10, exact=True)
        assert {hit.id for hit in hits} == {"a", "b", "c"}
    with closing(sqlite3.connect(copy)) as target:
        assert target.execute(select, ("shared",)).fetchall()[:2] == original
    assert lsh_rows(path) == projection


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


RC3_SCHEMA = Path(__file__).with_name("fixtures") / "beaver-2.0rc3.sql"


def rc3_hot_wal(source):
    writer = sqlite3.connect(source)
    writer.executescript(RC3_SCHEMA.read_text())
    assert writer.execute("PRAGMA journal_mode=WAL").fetchone() == ("wal",)
    writer.execute("PRAGMA wal_autocheckpoint=0")
    with writer:
        writer.execute("INSERT INTO __beaver_lists__ VALUES ('a', 1.25, '42')")
    # Pin a current read mark before comparing the WAL coordination bytes.
    writer.execute("BEGIN")
    assert writer.execute("SELECT item_value FROM __beaver_lists__").fetchone() == (
        "42",
    )
    assert Path(str(source) + "-wal").stat().st_size > 32
    return writer


def source_digests(source):
    # Closing another descriptor in the writer process drops its POSIX locks.
    # Hash from a separate process while SQLite keeps the live snapshot pinned.
    return subprocess.check_output(
        [
            sys.executable,
            "-c",
            """
import hashlib
from pathlib import Path
import sys

source = Path(sys.argv[1])
for path in sorted(source.parent.glob(source.name + '*')):
    print(path.name, hashlib.sha256(path.read_bytes()).hexdigest())
""",
            str(source),
        ],
        text=True,
    )


def test_hot_rc3_recovery_refuses_hardlinks(tmp_path):
    source = tmp_path / "rc3.db"
    alias = tmp_path / "alias.db"
    destination = tmp_path / "copy.db"
    with closing(rc3_hot_wal(source)):
        alias.hardlink_to(source)
        before = source_digests(source)
        # The alias has no WAL. Opening it first can silently miss row 42.
        with pytest.raises(BeaverReadOnlyError, match="hard links"):
            recover_real_lists(alias, destination)
        assert source_digests(source) == before
        assert not list(tmp_path.glob("alias.db-*"))
        assert not destination.exists()
        alias.unlink()
        assert recover_real_lists(source, destination) == 1
        assert source_digests(source) == before


def test_hot_rc3_recovery_reserves_absent_canonical_sidecar(tmp_path):
    source = tmp_path / "rc3.db"
    alias_dir = tmp_path / "nested"
    alias_dir.mkdir()
    destination = alias_dir / ".." / "rc3.db-journal"
    with closing(rc3_hot_wal(source)):
        before = source_digests(source)
        assert not destination.exists()
        with pytest.raises(ValueError, match="source SQLite sidecar"):
            recover_real_lists(alias_dir / ".." / source.name, destination)
        assert source_digests(source) == before


@pytest.mark.skipif(sys.platform != "linux", reason="Linux fsync interposition")
@pytest.mark.parametrize(
    "point,fail", [("staging", False), ("directory", False), ("directory", True)]
)
def test_recovery_sigint_publication_boundary(tmp_path, point, fail):
    source = tmp_path / "rc3.db"
    output = tmp_path / "output"
    output.mkdir()
    destination = output / "copy.db"
    acknowledged = output / "cancel-requested"
    library = tmp_path / "fsync.so"
    subprocess.run(
        [
            "cc",
            "-shared",
            "-fPIC",
            "-o",
            str(library),
            str(Path(__file__).with_name("backup_fsync.c")),
            "-ldl",
        ],
        check=True,
    )
    code = """
import sys
from pathlib import Path
from beaver_spike import PublishedNotDurable
from beaver_spike import migrate

OriginalCancel = migrate.MigrationCancel
class ObservedCancel:
    def __init__(self):
        self.token = OriginalCancel()
    def cancel(self):
        self.token.cancel()
        Path(sys.argv[3]).touch()

migrate.MigrationCancel = ObservedCancel
native = migrate._recover_real_lists
def run(source, destination, observed):
    return native(source, destination, observed.token)
migrate._recover_real_lists = run
try:
    print('completed', migrate.recover_real_lists(*sys.argv[1:3]))
except KeyboardInterrupt:
    print('cancelled')
except PublishedNotDurable:
    print('published-not-durable')
"""
    env = dict(
        os.environ,
        LD_PRELOAD=str(library),
        C9_SYNC_DIRECTORY=str(output),
        C9_SYNC_POINT=point,
    )
    if fail:
        env["C9_SYNC_FAIL"] = "1"

    def until(predicate):
        deadline = time.monotonic() + 8
        while not predicate():
            assert child.poll() is None, child.communicate()
            assert (
                time.monotonic() < deadline
            ), "timed out waiting for subprocess handshake"
            time.sleep(0.01)

    with closing(rc3_hot_wal(source)):
        before = source_digests(source)
        child = subprocess.Popen(
            [
                sys.executable,
                "-c",
                code,
                str(source),
                str(destination),
                str(acknowledged),
            ],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            until(lambda: list(output.glob("sync-*")))
            assert destination.exists() == (point == "directory")
            child.send_signal(signal.SIGINT)
            until(acknowledged.exists)
            (output / "release").touch()
            stdout, stderr = child.communicate(timeout=10)
        finally:
            if child.poll() is None:
                child.kill()
                child.communicate(timeout=5)
        assert child.returncode == 0, stderr
        expected = (
            "cancelled"
            if point == "staging"
            else ("published-not-durable" if fail else "completed 1")
        )
        assert stdout.strip() == expected
        assert not list(output.glob(".beaver-*"))
        assert source_digests(source) == before
        if point == "staging":
            assert not destination.exists()
            assert recover_real_lists(source, destination) == 1
        else:
            with pytest.raises(FileExistsError):
                recover_real_lists(source, destination)
        with closing(sqlite3.connect(destination)) as copy:
            assert copy.execute(
                "SELECT item_value FROM __beaver_lists__"
            ).fetchall() == [("42",)]
