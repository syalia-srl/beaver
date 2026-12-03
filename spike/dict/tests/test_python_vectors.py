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


@pytest.mark.asyncio
@pytest.mark.parametrize("tiny_count", [80, 12])
async def test_calibration_matches_public_id_overlap(tmp_path, tiny_count):
    import sqlite3
    from math import hypot, sqrt

    path = tmp_path / "calibration.db"
    rows = {f"a{i:02}": [1.1e-5, 0] for i in range(tiny_count)}
    rows["z"] = [1, 1]
    queries = [rows[sorted(rows)[i * len(rows) // 4]] for i in range(4)]

    def rank(query, item):
        item_id, values = item
        dot = sum(a * b for a, b in zip(query, values))
        score = max(0, (1 - dot / (hypot(*query) * hypot(*values) + 1e-10)) / 2)
        return score, item_id

    async with AsyncBeaverDB(path) as db:
        vectors = db.vectors("emb", exact_bytes=1)
        for item_id, values in rows.items():
            await vectors.set(item_id, values)
        await vectors.create_index()
        curve = await vectors.calibrate(k=1, samples=4)
        expected = [
            min(rows.items(), key=lambda item: rank(q, item))[0] for q in queries
        ]
        for q, item_id in zip(queries, expected):
            hits, _ = await vectors.near(q, k=1, exact=True)
            assert [hit.id for hit in hits] == [item_id] == ["z"]

        # Choose each width in turn through public near(), independently of
        # the measured recall that we are checking.
        assert [p["ef"] for p in curve] == [
            16,
            24,
            32,
            48,
            64,
            96,
            128,
            192,
            256,
            384,
            512,
            768,
            1024,
        ]
        for point in curve:
            with sqlite3.connect(path) as sql:
                sql.execute(
                    "UPDATE __beaver_vector_calibration__ SET recall=(ef=?), recall_sd=0",
                    (point["ef"],),
                )
            overlaps = []
            for q, item_id in zip(queries, expected):
                hits, stats = await vectors.near(q, k=1, recall=0.95)
                assert stats["exact"] is False
                assert stats["ef"] == point["ef"]
                overlaps.append(int(item_id in {hit.id for hit in hits}))
            mean = sum(overlaps) / len(overlaps)
            sd = sqrt(sum((x - mean) ** 2 for x in overlaps) / len(overlaps))
            assert point["samples"] == len(overlaps)
            assert point["recall"] == mean, (tiny_count, point["ef"], overlaps)
            assert point["sd"] == pytest.approx(sd)

        # Restore the real curve and check width selection and estimation.
        await vectors.calibrate(k=1, samples=4)
        hits, stats = await vectors.near(queries[0], k=1, recall=0.95)
        assert [hit.id for hit in hits] == (["a00"] if tiny_count == 80 else ["z"])
        assert (stats["ef"], stats["recall"], stats["saturated"]) == (
            (1024, 0.0, True) if tiny_count == 80 else (16, 1.0, False)
        )
        print(f"{tiny_count} tiny rows: {[(p['ef'], p['recall']) for p in curve]}")
        print(f"target .95: {hits[0].id}, {stats}")

    # Recreate the rows written by the old scorer: bare epoch timestamp and
    # a perfect curve. Reopen through both read-only and writable handles.
    with sqlite3.connect(path) as sql:
        sql.execute(
            "UPDATE __beaver_vector_calibration__ "
            "SET measured_at='1796300000', recall=1.0, recall_sd=0"
        )
    for read_only in (True, False):
        async with AsyncBeaverDB(path, read_only=read_only) as db:
            vectors = db.vectors("emb")
            assert (await vectors.stats())["calibrated"] is False
            with pytest.raises(KeyError, match="calibrate"):
                await vectors.near(queries[0], k=1, recall=0.95)
            _, stats = await vectors.near(queries[0], k=1)
            assert stats["exact"] is False and stats["recall"] is None
            if not read_only:
                await vectors.calibrate(k=1, samples=4)
    async with AsyncBeaverDB(path, read_only=True) as db:
        vectors = db.vectors("emb")
        assert (await vectors.stats())["calibrated"] is True
        _, reopened = await vectors.near(queries[0], k=1, recall=0.95)
        assert (reopened["ef"], reopened["recall"], reopened["saturated"]) == (
            (1024, 0.0, True) if tiny_count == 80 else (16, 1.0, False)
        )
