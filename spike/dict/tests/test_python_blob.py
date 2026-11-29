"""Public blob adapter against the installed wheel."""

import io
import json
import sqlite3

import pytest

from beaver_spike import AsyncBeaverDB, BlobItem


def test_factory_and_item_shape(tmp_path):
    with pytest.raises(TypeError, match="name"):
        AsyncBeaverDB(tmp_path / "shape.db").blob(1)
    with pytest.raises(ValueError, match="nonempty"):
        AsyncBeaverDB(tmp_path / "shape.db").blob("")
    item = BlobItem("k", b"data", {"n": 1})
    assert item._fields == ("key", "data", "metadata")
    assert tuple(item) == ("k", b"data", {"n": 1})


@pytest.mark.asyncio
async def test_store_round_trip_and_view():
    async with AsyncBeaverDB(":memory:") as db:
        store = db.blob("files")
        await store.put("a", b"binary\x00\xff", {"kind": "raw", "n": 1})
        await store.put("b", b"")
        await store.set("c", b"text")
        assert await store.count() == 3
        assert await store.get("a") == b"binary\x00\xff"
        item = await store.fetch("a")
        assert (item.key, item.data, item.metadata) == (
            "a",
            b"binary\x00\xff",
            {"kind": "raw", "n": 1},
        )
        assert await store.fetch("b") == BlobItem("b", b"", None)
        assert await store.contains("c")
        assert not await store.contains("missing")
        assert [key async for key in store.keys()] == ["a", "b", "c"]
        assert [key async for key in store] == ["a", "b", "c"]
        assert [(key, data) async for key, data in store.items()] == [
            ("a", b"binary\x00\xff"),
            ("b", b""),
            ("c", b"text"),
        ]

        await store.delete("b")
        with pytest.raises(KeyError):
            await store.delete("b")
        assert await store.count() == 2
        await store.clear()
        assert await store.count() == 0
        for call in (store.get, store.fetch, store.delete):
            with pytest.raises(KeyError):
                await call("a")


@pytest.mark.asyncio
async def test_payload_type_and_replacement():
    async with AsyncBeaverDB(":memory:") as db:
        store = db.blob("files")
        with pytest.raises(TypeError, match="bytes"):
            await store.put("a", "text")
        with pytest.raises(TypeError, match="bytes"):
            await store.set("a", bytearray(b"text"))
        await store.put("a", b"one", {"n": 1})
        await store.put("a", b"two")
        assert await store.get("a") == b"two"
        assert (await store.fetch("a")).metadata is None
        assert await store.count() == 1


@pytest.mark.asyncio
async def test_dump_and_load_both_formats(tmp_path):
    async with AsyncBeaverDB(tmp_path / "dump.db") as db:
        store = db.blob("files")
        await store.put("a", b"binary\x00\xff", {"kind": "raw", "n": 1})
        await store.put("b", b"plain")

        metadata_only = await store.dump()
        assert metadata_only["metadata"] == {
            "type": "BlobStore",
            "name": "files",
            "count": 2,
        }
        assert metadata_only["items"][0] == {
            "key": "a",
            "metadata": {"kind": "raw", "n": 1},
            "size": 8,
            "payload": None,
        }
        carried = await store.dump(payload=True)
        assert carried["items"][0]["payload"] == "YmluYXJ5AP8="

        jsonl = io.StringIO()
        await store.dump(jsonl, format="jsonl")
        lines = jsonl.getvalue().splitlines()
        assert [json.loads(line)["key"] for line in lines] == ["a", "b"]
        assert json.loads(lines[0])["payload"] == "YmluYXJ5AP8="
        with pytest.raises(ValueError, match="JSONL"):
            await store.dump(format="jsonl")
        with pytest.raises(ValueError, match="format"):
            await store.dump(format="yaml")

        other = db.blob("other")
        for text, format in (
            (json.dumps(carried), "json"),
            (jsonl.getvalue(), "jsonl"),
        ):
            with io.StringIO(text) as source:
                await other.load(source, format=format)
            assert await other.get("a") == b"binary\x00\xff"
            assert (await other.fetch("a")).metadata == {"kind": "raw", "n": 1}
            assert await other.count() == 2
        with io.StringIO(json.dumps(carried)) as source:
            await other.load(source, strategy="append")
        assert await other.count() == 2
        with pytest.raises(ValueError, match="strategy"):
            await other.load(io.StringIO("{}"), strategy="merge")

        with pytest.raises(ValueError, match="no payload"):
            await other.load(io.StringIO(json.dumps(metadata_only)))
        with pytest.raises(ValueError, match="base64"):
            await other.load(
                io.StringIO(json.dumps({"items": [{"key": "a", "payload": "abcde"}]}))
            )
        with pytest.raises(ValueError, match="object"):
            await other.load(io.StringIO("[]"))
        with pytest.raises(ValueError, match="items"):
            await other.load(io.StringIO('{"items": 1}'))
        # The failed loads left the previous rows untouched.
        assert await other.count() == 2

        path = tmp_path / "files.json"
        with open(path, "w", encoding="utf-8") as target:
            await store.dump(target, payload=True)
        assert json.loads(path.read_text(encoding="utf-8"))["metadata"]["count"] == 2


@pytest.mark.asyncio
async def test_batches_and_transaction_scope():
    async with AsyncBeaverDB(":memory:") as db:
        store = db.blob("files")
        async with store.batched() as batch:
            batch.put("a", b"one", {"n": 1})
            batch.put("b", b"two")
        assert await store.count() == 2
        assert (await store.fetch("a")).metadata == {"n": 1}

        async with store.batched() as batch:
            batch.put("c", b"three")
        assert await store.count() == 3

        with pytest.raises(RuntimeError):
            async with store.batched() as batch:
                batch.put("d", b"four")
                raise RuntimeError("stop")
        assert not await store.contains("d")

        with pytest.raises(TypeError, match="bytes"):
            async with store.batched() as batch:
                batch.put("e", "five")

        async with db.transaction() as tx:
            await db.blob("files").put("f", b"six")
        assert await store.get("f") == b"six"

        with pytest.raises(RuntimeError):
            async with db.transaction():
                await db.blob("files").put("g", b"seven")
                raise RuntimeError("roll back")
        assert not await store.contains("g")
        assert await store.count() == 4


@pytest.mark.asyncio
async def test_released_file_round_trip(tmp_path):
    path = tmp_path / "released.db"
    raw = sqlite3.connect(path)
    raw.executescript(
        """
        CREATE TABLE __beaver_blobs__(
            store_name TEXT NOT NULL, key TEXT NOT NULL,
            data BLOB NOT NULL, metadata TEXT,
            PRIMARY KEY (store_name, key));
        INSERT INTO __beaver_blobs__ VALUES
            ('files', 'a', X'00FF', '{"n": 2}'),
            ('files', 'b', X'', NULL);
        PRAGMA user_version = 1;
        """
    )
    raw.commit()
    raw.close()

    async with AsyncBeaverDB(path) as db:
        store = db.blob("files")
        assert [key async for key in store.keys()] == ["a", "b"]
        assert await store.get("a") == b"\x00\xff"
        assert (await store.fetch("a")).metadata == {"n": 2}
        await store.put("c", b"new", {"n": 3})

    raw = sqlite3.connect(path)
    assert raw.execute("SELECT count(*) FROM __beaver_blobs__").fetchone() == (3,)
    assert raw.execute(
        "SELECT metadata FROM __beaver_blobs__ WHERE key='c'"
    ).fetchone() == ('{"n": 3}',)
    raw.close()
