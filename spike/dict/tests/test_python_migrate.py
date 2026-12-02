"""Differential lane: installed 2.5 migrator against the Rust copy migrator.

The fixture is shaped like a real 1.x file. The 2.5 interpreter creates a
genuine encrypted dictionary and a genuine 2.5 sketch payload; the test then
runs both migrators on the same source and compares the semantic contents.
Row counts alone are not acceptance: both copies are read back through the
installed 2.5 package and the 3.0 wheel.
"""

from __future__ import annotations

import hashlib
import json
import os
import sqlite3
import subprocess
import sys
from pathlib import Path

import pytest

from beaver_spike import AsyncBeaverDB
from beaver_spike.migrate import (
    BeaverLegacySchemaError,
    format_report,
    migrate_database,
    plan_migration,
)

REFERENCE = os.environ.get("REFERENCE_PYTHON")
SECRET = "correct horse battery staple"
HELPER = Path(__file__).with_name("migrate_25.py")

pytestmark = pytest.mark.skipif(
    not REFERENCE, reason="needs an installed beaver-db==2.5.0 interpreter"
)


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


def run_reference(*arguments: str) -> dict | None:
    output = subprocess.run(
        [REFERENCE, str(HELPER), *arguments],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    text = output.strip().splitlines()[-1] if output.strip() else ""
    return json.loads(text) if text else None


def make_fixture(path: Path, workspace: Path) -> None:
    encrypted_db = workspace / "encrypted.db"
    run_reference("encrypted", str(encrypted_db), SECRET)
    encrypted_rows = (
        sqlite3.connect(encrypted_db)
        .execute("SELECT dict_name, key, value, expires_at FROM __beaver_dicts__")
        .fetchall()
    )

    sketch_db = workspace / "sketch.db"
    run_reference("make-sketch", str(sketch_db), "1000")
    capacity, error_rate, data = run_reference("sketch-blob", str(sketch_db))
    data = bytes(data)

    connection = sqlite3.connect(path)
    connection.executescript(DDL)
    connection.execute(
        "INSERT INTO beaver_dicts VALUES ('__metadata__', 'version', '\"1.3.0\"', NULL)"
    )
    for row in encrypted_rows:
        connection.execute("INSERT INTO beaver_dicts VALUES (?, ?, ?, ?)", tuple(row))
    connection.executemany(
        "INSERT INTO beaver_lists VALUES ('events', ?, ?)",
        [
            (1.0, '"first"'),
            (2.0, '"second"'),
            (3.0, '"third"'),
        ],
    )
    connection.execute(
        "INSERT INTO beaver_collections VALUES (?, ?, ?, ?)",
        (
            "chunks",
            "item-1",
            bytes([0, 0, 128, 63, 0, 0, 0, 64]),
            json.dumps(
                {
                    "doc_name": "letter.pdf",
                    "content": "Habana lorem ipsum",
                    "nested": {"tag": "café"},
                }
            ),
        ),
    )
    connection.execute(
        "INSERT INTO beaver_collections VALUES (?, ?, NULL, ?)",
        ("chunks", "item-2", json.dumps({"content": "no vector here"})),
    )
    connection.execute(
        "INSERT INTO beaver_logs VALUES ('audit', 1.5, '{\"actor\":\"ana\"}')"
    )
    connection.execute(
        "INSERT INTO beaver_blobs VALUES ('media', 'k1', ?, '{\"n\":1}')",
        (b"\x00\x01\xff",),
    )
    connection.execute(
        "INSERT INTO beaver_priority_queues VALUES ('jobs', 1.0, 2.0, '\"first\"')"
    )
    connection.execute(
        "INSERT INTO beaver_sketches VALUES ('seen', 'approx_set', ?, ?, ?)",
        (capacity, error_rate, data),
    )
    connection.execute(
        "INSERT INTO beaver_edges VALUES ('g', 'a', 'b', 'knows', '{\"w\":1}')"
    )
    connection.execute(
        "INSERT INTO beaver_trigrams VALUES ('chunks', 'item-1', 'content', 'hab')"
    )
    connection.execute("INSERT INTO beaver_manager_versions VALUES ('m', 3)")
    connection.commit()
    connection.close()


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def dump(path: Path) -> dict:
    connection = sqlite3.connect(path)
    try:
        names = [
            row[0]
            for row in connection.execute(
                "SELECT name FROM sqlite_schema WHERE type='table' "
                "AND name NOT LIKE 'sqlite_%' ORDER BY name"
            )
        ]
        tables = {}
        for name in names:
            if (
                name.startswith("__beaver_fts_index__")
                and name != "__beaver_fts_index__"
            ):
                continue
            if name == "__beaver_fts_index__":
                rows = connection.execute(
                    "SELECT collection, item_id, field_path, field_content "
                    "FROM __beaver_fts_index__ ORDER BY 1, 2, 3, 4"
                ).fetchall()
            else:
                rows = connection.execute(f'SELECT * FROM "{name}"').fetchall()
                rows.sort(key=repr)
            tables[name] = rows
        return {
            "tables": tables,
            "user_version": connection.execute("PRAGMA user_version").fetchone()[0],
            "application_id": connection.execute("PRAGMA application_id").fetchone()[0],
        }
    finally:
        connection.close()


@pytest.mark.asyncio
async def test_rust_migrator_matches_installed_25_and_both_read_back(tmp_path):
    source = tmp_path / "legacy.db"
    make_fixture(source, tmp_path)
    before = digest(source)

    released = tmp_path / "released.db"
    reference_report = run_reference("migrate", str(source), str(released))

    plan = plan_migration(str(source))
    assert plan.dry_run is True
    assert plan.legacy_version == "1.3.0"
    assert plan.dicts == reference_report["dicts"]
    assert plan.lists == reference_report["lists"]
    assert plan.documents == reference_report["documents"]
    assert plan.vectors == reference_report["vectors"]
    assert plan.copied == reference_report["copied"]
    assert plan.total_rows == reference_report["total_rows"]
    assert "SPLIT-BRAIN" not in format_report(plan)
    # The dry-run text is byte-for-byte the installed 2.5 text, including the
    # DROPPED reasons that used to say "2.5" instead of "2.x".
    assert format_report(plan) == run_reference("format-plan", str(source))

    rust = tmp_path / "rust.db"
    report = await migrate_database(str(source), str(rust))
    assert report.total_rows == reference_report["total_rows"]
    assert digest(source) == before
    assert format_report(report).replace(str(rust), "<dest>") == reference_report[
        "formatted"
    ].replace(str(released), "<dest>")

    assert dump(rust) == dump(released)

    # The installed 2.5 package reads the Rust copy directly.
    released_read = run_reference("read", str(released), SECRET)
    rust_read = run_reference("read", str(rust), SECRET)
    assert rust_read == released_read
    assert rust_read["theme"] == "dark"
    assert rust_read["list"] == ["first", "second", "third"]
    assert rust_read["log"] == [{"actor": "ana"}]
    assert rust_read["blob"] == [0, 1, 255]
    assert rust_read["vector"] == [1.0, 2.0]
    assert rust_read["match"] == ["item-1"]
    assert rust_read["encrypted"] == {"role": "admin"}
    assert rust_read["sketch"] == 999

    # The 3.0 read-only handle reads the archived sketch through the legacy
    # shape before the writable open moves it aside.
    async with AsyncBeaverDB(str(rust), read_only=True) as db:
        assert await db.sketch("seen").count() == 999

    # The 3.0 wheel reads the same copy through its own managers.
    async with AsyncBeaverDB(str(rust)) as db:
        assert await db.dict("settings").get("theme") == "dark"
        assert await db.dict("users", secret=SECRET).get("alice") == {"role": "admin"}
        assert [value async for value in db.list("events")] == [
            "first",
            "second",
            "third",
        ]
        assert [item.data for item in await db.log("audit").range()] == [
            {"actor": "ana"}
        ]
        assert list(await db.blob("media").get("k1")) == [0, 1, 255]
        assert (await db.docs("chunks").get("item-1")).body["doc_name"] == "letter.pdf"
        assert [
            hit.document.id for hit in await db.docs("chunks").search("Habana")
        ] == ["item-1"]
        assert await db.vectors("chunks").get("item-1") == [1.0, 2.0]
        assert (await db.graph("g").get("a", "b", "knows")).metadata == {"w": 1}


@pytest.mark.asyncio
async def test_dry_run_errors_and_native_rounding(tmp_path):
    source = tmp_path / "legacy.db"
    make_fixture(source, tmp_path)
    destination = tmp_path / "copy.db"

    # The real run refuses an existing destination; the dry run writes nothing.
    destination.write_bytes(b"occupied")
    with pytest.raises(FileExistsError):
        await migrate_database(str(source), str(destination))
    assert destination.read_bytes() == b"occupied"
    destination.unlink()
    before = set(tmp_path.iterdir())
    assert plan_migration(str(source)).dry_run
    assert set(tmp_path.iterdir()) == before

    plain = tmp_path / "plain.db"
    connection = sqlite3.connect(plain)
    connection.execute("CREATE TABLE app (id INTEGER)")
    connection.commit()
    connection.close()
    with pytest.raises(BeaverLegacySchemaError):
        plan_migration(str(plain))

    split = tmp_path / "split.db"
    make_fixture(split, tmp_path)
    connection = sqlite3.connect(split)
    connection.execute(
        "CREATE TABLE __beaver_dicts__ (dict_name TEXT NOT NULL, key TEXT NOT NULL, "
        "value TEXT NOT NULL, expires_at REAL, PRIMARY KEY (dict_name, key))"
    )
    connection.commit()
    connection.close()
    with pytest.raises(BeaverLegacySchemaError, match="SPLIT-BRAIN"):
        await migrate_database(str(split), str(tmp_path / "split-copy.db"))

    # A native 3.0 sketch keeps rounding; a legacy payload truncates.
    native = tmp_path / "native.db"
    async with AsyncBeaverDB(str(native)) as db:
        sketch = db.sketch("seen", capacity=1000, error_rate=0.01)
        for index in range(1000):
            await sketch.add(f"member-{index}".encode())
        assert abs(await sketch.count() - 1000) <= 10


@pytest.mark.asyncio
async def test_multi_chunk_archive_matches_25(tmp_path):
    source = tmp_path / "legacy.db"
    make_fixture(source, tmp_path)
    connection = sqlite3.connect(source)
    connection.execute("BEGIN")
    connection.executemany(
        "INSERT INTO beaver_dicts VALUES ('bulk', ?, ?, NULL)",
        [(f"k{index:05}", json.dumps(f"v{index}")) for index in range(1_237)],
    )
    connection.executemany(
        "INSERT INTO beaver_lists VALUES ('bulk-list', ?, ?)",
        [(index + 1.0, json.dumps(f"item-{index:05}")) for index in range(1_201)],
    )
    connection.executemany(
        "INSERT INTO beaver_logs VALUES ('bulk', ?, ?)",
        [(index + 1.0, json.dumps({"n": index})) for index in range(701)],
    )
    connection.executemany(
        "INSERT INTO beaver_blobs VALUES ('bulk', ?, ?, NULL)",
        [(f"b{index:05}", bytes([index % 256]) * 3) for index in range(701)],
    )
    connection.executemany(
        "INSERT INTO beaver_priority_queues VALUES ('bulk', 1.0, ?, ?)",
        [(index + 1.0, json.dumps(f"q{index}")) for index in range(701)],
    )
    connection.executemany(
        "INSERT INTO beaver_collections VALUES ('bulk', ?, ?, ?)",
        [
            (
                f"d{index:05}",
                bytes([index % 256]) * 4,
                json.dumps({"content": f"doc {index}"}),
            )
            for index in range(701)
        ],
    )
    connection.execute("COMMIT")
    connection.close()

    released = tmp_path / "released.db"
    reference_report = run_reference("migrate", str(source), str(released))
    rust = tmp_path / "rust.db"
    report = await migrate_database(str(source), str(rust))
    assert report.total_rows == reference_report["total_rows"]
    assert report.dicts["bulk"] == 1_237
    assert report.lists["bulk-list"] == 1_201
    assert report.documents["bulk"] == 701
    assert report.vectors["bulk"] == 701
    assert dump(rust) == dump(released)


@pytest.mark.asyncio
async def test_partial_legacy_archive_is_refused_with_a_typed_error(tmp_path):
    source = tmp_path / "partial.db"
    connection = sqlite3.connect(source)
    connection.execute(
        "CREATE TABLE beaver_logs ("
        "log_name TEXT NOT NULL, timestamp REAL NOT NULL, data TEXT NOT NULL, "
        "PRIMARY KEY (log_name, timestamp))"
    )
    connection.commit()
    connection.close()

    with pytest.raises(BeaverLegacySchemaError, match="missing beaver_dicts"):
        plan_migration(str(source))
    destination = tmp_path / "copy.db"
    with pytest.raises(BeaverLegacySchemaError, match="missing beaver_dicts"):
        await migrate_database(str(source), str(destination))
    assert not destination.exists()

    # Installed 2.5 also refuses, although with a raw OperationalError. The
    # typed subclass is the deliberate 3.0 improvement.
    with pytest.raises(Exception):
        run_reference("migrate", str(source), str(tmp_path / "reference.db"))
