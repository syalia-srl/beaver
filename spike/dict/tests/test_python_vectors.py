"""Public vector adapter against the installed wheel."""

import pytest

from beaver_spike import AsyncBeaverDB, VectorHit


def test_factory_shape_and_validation(tmp_path):
    db = AsyncBeaverDB(tmp_path / "shape.db")
    with pytest.raises(TypeError, match="name"):
        db.vectors(1)
    with pytest.raises(ValueError, match="nonempty"):
        db.vectors("")
    with pytest.raises(ValueError, match="metric"):
        db.vectors("emb", metric="hamming")
    hit = VectorHit("a", 0.5, {"n": 1})
    assert hit._fields == ("id", "distance", "metadata", "vector", "score")


@pytest.mark.asyncio
async def test_store_round_trip_and_metadata():
    async with AsyncBeaverDB(":memory:") as db:
        collection = db.vectors("emb")
        await collection.set("a", [1.0, 0.0], {"kind": "a"})
        await collection.set("b", [0.0, 1.0])
        await collection.set("c", [0.5, 0.5], {"kind": "c"})
        assert await collection.count() == 3
        assert (await collection.get("a")).model_dump() == {
            "id": "a",
            "vector": [1.0, 0.0],
            "metadata": {"kind": "a"},
            "score": 0.0,
        }
        hits, stats = await collection.near([1.0, 0.0], k=2)
        assert [hit.id for hit in hits] == ["a", "c"]
        assert hits[0].metadata == {"kind": "a"}
        assert stats["exact"] is True
        assert stats["recall"] == 1.0
        await collection.delete("a")
        assert await collection.count() == 2
        with pytest.raises(KeyError):
            await collection.get("a")
        await collection.clear()
        assert await collection.count() == 0


@pytest.mark.asyncio
async def test_dimension_and_metric_are_enforced():
    async with AsyncBeaverDB(":memory:") as db:
        collection = db.vectors("emb", dim=2, metric="euclid")
        await collection.set("a", [1.0, 2.0])
        with pytest.raises(ValueError, match="2 dimensions"):
            await collection.set("b", [1.0, 2.0, 3.0])
        config = await collection.config()
        assert config["dim"] == 2
        assert config["metric"] == "euclid"


@pytest.mark.asyncio
async def test_the_graph_answers_above_the_budget(tmp_path):
    async with AsyncBeaverDB(tmp_path / "graph.db") as db:
        collection = db.vectors("emb", dim=4, exact_bytes=8)
        for index in range(200):
            await collection.set(
                f"v{index:03}",
                [
                    float(index) / 200.0,
                    float(200 - index) / 200.0,
                    float(index % 7) / 7.0,
                    1.0,
                ],
            )
        report = await collection.create_index()
        assert report["nodes"] == 200
        hits, stats = await collection.near([0.5, 0.5, 0.5, 1.0], k=3)
        assert len(hits) == 3
        assert stats["exact"] is False
        assert stats["ef"] >= 64
        assert stats["visited"] > 0
        # A recall target needs the measured curve first.
        with pytest.raises(KeyError, match="calibrate"):
            await collection.near([0.5, 0.5, 0.5, 1.0], k=3, recall=0.9)
        curve = await collection.calibrate(k=3, samples=8)
        assert len(curve) == 13
        assert curve[-1]["recall"] >= 0.9
        hits, stats = await collection.near([0.5, 0.5, 0.5, 1.0], k=3, recall=0.9)
        assert stats["recall"] is not None
        assert stats["saturated"] is False
        summary = await collection.stats()
        assert summary["calibrated"] is True
        assert summary["stale"] is False
        assert summary["indexed"] == 200


@pytest.mark.asyncio
@pytest.mark.parametrize("graph", [False, True])
async def test_cache_transaction_visibility(tmp_path, graph):
    path = tmp_path / "visibility.db"

    async def ids(vectors):
        hits, stats = await vectors.near([1.0, 0.0])
        assert stats["exact"] is (not graph)
        return [hit.id for hit in hits]

    async with AsyncBeaverDB(path) as writer, AsyncBeaverDB(path) as reader:
        vectors = writer.vectors("emb", exact_bytes=1 if graph else None)
        other = reader.vectors("emb")
        await vectors.set("kept", [0.0, 1.0])
        if graph:
            await vectors.create_index()
        assert await ids(vectors) == ["kept"]

        with pytest.raises(RuntimeError, match="rollback probe"):
            async with writer.transaction():
                await vectors.set("pending", [1.0, 0.0])
                assert await ids(vectors) == ["pending", "kept"]
                raise RuntimeError("rollback probe")
        with pytest.raises(KeyError):
            await vectors.get("pending")
        assert (await vectors.stats())["count"] == 1
        assert await ids(vectors) == ["kept"]
        assert await ids(other) == ["kept"]

        async with writer.transaction():
            await vectors.set("pending", [1.0, 0.0])
            assert await ids(vectors) == ["pending", "kept"]
            assert await ids(other) == ["kept"]
        assert await ids(vectors) == ["pending", "kept"]
        assert await ids(other) == ["pending", "kept"]

        with pytest.raises(RuntimeError, match="rollback probe"):
            async with writer.transaction():
                await vectors.delete("kept")
                assert await ids(vectors) == ["pending"]
                raise RuntimeError("rollback probe")
        assert await ids(vectors) == ["pending", "kept"]
        await other.delete("pending")
        assert await ids(vectors) == ["kept"]


@pytest.mark.asyncio
async def test_indexed_singleton_replacement(tmp_path):
    path = tmp_path / "singleton.db"

    async def check(vectors, expected):
        for exact in (False, True):
            hits, stats = await vectors.near([1.0, 0.0], k=4, exact=exact)
            assert stats["exact"] is exact
            assert [(hit.id, hit.vector, hit.metadata) for hit in hits] == expected

    replaced = ("a", [1.0, 0.0], {"tag": "new"})
    second = ("b", [0.0, 1.0], {"tag": "second"})
    async with AsyncBeaverDB(path) as db:
        v = db.vectors("emb", exact_bytes=1)
        await v.set("a", [0.0, 1.0], {"tag": "old"})
        await v.create_index()
        await v.set(*replaced)
        await v.set(*second)
        await check(v, [replaced, second])

        with pytest.raises(RuntimeError, match="rollback replacement"):
            async with db.transaction():
                await v.delete("a")
                await v.delete("b")
                assert await v.count() == 0
                await v.set("a", [-1.0, 0.0])
                await check(v, [("a", [-1.0, 0.0], None)])
                raise RuntimeError("rollback replacement")
        await check(v, [replaced, second])

    async with AsyncBeaverDB(path) as db:
        await check(db.vectors("emb"), [replaced, second])
