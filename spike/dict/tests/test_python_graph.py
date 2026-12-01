"""Graphs through the installed wheel."""

import pytest
from pydantic import BaseModel, ValidationError

from beaver_spike import AsyncBeaverDB, AsyncBeaverGraph, Edge


class Meta(BaseModel):
    since: int
    note: str = "none"


def test_factory_shape_and_validation(tmp_path):
    db = AsyncBeaverDB(tmp_path / "shape.db")
    with pytest.raises(TypeError, match="non-empty"):
        db.graph("")
    with pytest.raises(TypeError, match="non-empty"):
        db.graph(1)
    graph = db.graph("social")
    assert isinstance(graph, AsyncBeaverGraph)
    assert graph.name == "social"
    assert db.graphs("social").name == "social"


@pytest.mark.asyncio
async def test_nine_operations_and_metadata(tmp_path):
    async with AsyncBeaverDB(tmp_path / "graph.db") as db:
        graph = db.graph("social")
        await graph.link("alice", "bob", "follows", {"since": 2020})
        await graph.link("alice", "bob", "blocks", None)
        await graph.link("alice", "carol", "follows", {"since": 2021})
        await graph.link("alice", "bob", "follows", {"since": 2022})

        assert await graph.count() == 3
        assert await graph.linked("alice", "bob", "follows")
        assert not await graph.linked("alice", "dave", "follows")
        edge = await graph.get("alice", "bob", "follows")
        assert isinstance(edge, Edge)
        assert (edge.source, edge.target, edge.label) == ("alice", "bob", "follows")
        assert edge.metadata == {"since": 2022}

        assert [x async for x in graph.children("alice")] == ["bob", "bob", "carol"]
        assert [x async for x in graph.children("alice", "follows")] == ["bob", "carol"]
        assert [x async for x in graph.children("alice", "")] == ["bob", "bob", "carol"]
        assert [x async for x in graph.parents("bob")] == ["alice", "alice"]
        assert [x async for x in graph.parents("bob", "blocks")] == ["alice"]

        edges = [x async for x in graph.edges("alice")]
        assert [(x.target, x.label) for x in edges] == [
            ("bob", "blocks"),
            ("bob", "follows"),
            ("carol", "follows"),
        ]
        assert [x async for x in graph.edges("alice", "follows")] == edges[1:]

        with pytest.raises(KeyError, match="Edge not found"):
            await graph.get("alice", "dave", "follows")

        await graph.unlink("alice", "bob", "blocks")
        await graph.unlink("alice", "absent", "edge")
        assert await graph.count() == 2
        await graph.clear()
        assert await graph.count() == 0
        await graph.clear()


@pytest.mark.asyncio
async def test_a_model_validates_on_read(tmp_path):
    async with AsyncBeaverDB(tmp_path / "model.db") as db:
        graph = db.graph("social", Meta)
        await graph.link("a", "b", "knows", Meta(since=2020))
        edge = await graph.get("a", "b", "knows")
        assert edge.metadata == Meta(since=2020)
        assert (await graph.get("a", "b", "knows")).metadata.note == "none"

        # 2.5 did not validate a mapping on write; the read refuses it.
        await graph.link("bad", "b", "knows", {"since": "not an int"})
        with pytest.raises(ValidationError):
            await graph.get("bad", "b", "knows")


@pytest.mark.asyncio
async def test_empty_metadata_is_null_and_reads_back_as_none(tmp_path):
    async with AsyncBeaverDB(tmp_path / "null.db") as db:
        graph = db.graph("social")
        await graph.link("a", "b", "none", None)
        await graph.link("a", "c", "empty", {})
        assert (await graph.get("a", "b", "none")).metadata is None
        # 2.5 raised TypeError here; 3.0 reports the NULL it stored.
        assert (await graph.get("a", "c", "empty")).metadata is None
        edges = [x async for x in graph.edges("a")]
        assert [edge.metadata for edge in edges] == [None, None]


@pytest.mark.asyncio
async def test_a_graph_joins_a_transaction(tmp_path):
    path = tmp_path / "tx.db"
    async with AsyncBeaverDB(path) as db:
        async with db.transaction():
            graph = db.graph("tx")
            await graph.link("kept", "b", "L")
            assert await graph.count() == 1

        with pytest.raises(RuntimeError, match="roll back"):
            async with db.transaction():
                graph = db.graph("tx")
                await graph.link("discarded", "b", "L")
                assert await graph.count() == 2
                raise RuntimeError("roll back")

        assert await db.graph("tx").count() == 1
        assert not await db.graph("tx").linked("discarded", "b", "L")

    async with AsyncBeaverDB(path) as db:
        assert await db.graph("tx").count() == 1
        assert await db.graph("tx").linked("kept", "b", "L")


@pytest.mark.asyncio
async def test_null_metadata_reads_as_none_with_and_without_a_model(tmp_path):
    """2.5 raised TypeError without a model and ValidationError with one.

    3.0 parses a NULL row as ``None`` in both cases: a missing value is not an
    invalid value, and a model validates a value only when one exists.
    """
    async with AsyncBeaverDB(tmp_path / "null-model.db") as db:
        plain = db.graph("plain")
        modelled = db.graph("modelled", Meta)
        for graph in (plain, modelled):
            await graph.link("a", "b", "none", None)
            await graph.link("a", "c", "empty", {})

        assert (await plain.get("a", "b", "none")).metadata is None
        assert (await plain.get("a", "c", "empty")).metadata is None
        assert (await modelled.get("a", "b", "none")).metadata is None
        assert (await modelled.get("a", "c", "empty")).metadata is None
        assert [e.metadata async for e in modelled.edges("a")] == [None, None]

        # A present value still validates under the model.
        await modelled.link("a", "d", "known", Meta(since=2024))
        assert (await modelled.get("a", "d", "known")).metadata == Meta(since=2024)


@pytest.mark.asyncio
async def test_traversal_order_is_the_primary_key_not_insertion_order(tmp_path):
    async with AsyncBeaverDB(tmp_path / "order.db") as db:
        graph = db.graph("order")
        for source in ("z", "a", "m"):
            await graph.link(source, "order", "L")
        for target in ("z", "a", "m"):
            await graph.link("source", target, "L")

        assert [x async for x in graph.parents("order")] == ["a", "m", "z"]
        assert [x async for x in graph.children("source")] == ["a", "m", "z"]
        assert [(edge.target, edge.label) async for edge in graph.edges("source")] == [
            ("a", "L"),
            ("m", "L"),
            ("z", "L"),
        ]
