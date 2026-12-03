"""Public document adapter against the installed wheel."""

import io
import json
import sqlite3
import uuid

import pytest

from beaver_spike import (
    AsyncBeaverDB,
    Document,
    ScoredDocument,
    q,
)


def test_factory_and_models(tmp_path):
    with pytest.raises(TypeError, match="name"):
        AsyncBeaverDB(tmp_path / "shape.db").docs(1)
    with pytest.raises(ValueError, match="nonempty"):
        AsyncBeaverDB(tmp_path / "shape.db").docs("")
    document = Document(id="a", body={"title": "t"})
    assert document.body == {"title": "t"}
    scored = ScoredDocument(document=document, score=1.5)
    assert scored.document.id == "a" and scored.score == 1.5


@pytest.mark.asyncio
async def test_index_and_read_round_trip():
    async with AsyncBeaverDB(":memory:") as db:
        docs = db.docs("notes")
        first = await docs.index(body={"title": "one"}, fuzzy=True)
        assert uuid.UUID(first.id).hex == first.id
        second = await docs.index(id="fixed", body={"title": "two"})
        assert second.id == "fixed"
        assert await docs.count() == 2
        assert (await docs.get("fixed")).body == {"title": "two"}
        assert [doc.id async for doc in docs] == sorted(["fixed", first.id])
        assert [
            doc.id for doc in await docs.get_many([first.id, "missing", "fixed"])
        ] == sorted(["fixed", first.id])
        with pytest.raises(KeyError):
            await docs.get("missing")
        with pytest.raises(ValueError, match="document' or 'body"):
            await docs.index()

        await docs.drop(second)
        await docs.drop("fixed")
        assert await docs.count() == 1
        await docs.clear()
        assert await docs.count() == 0


@pytest.mark.asyncio
async def test_typed_bodies_validate():
    from pydantic import BaseModel

    class Note(BaseModel):
        title: str
        rank: int = 0

    async with AsyncBeaverDB(":memory:") as db:
        docs = db.docs("notes", model=Note)
        note = await docs.index(body=Note(title="typed", rank=2), fuzzy=True)
        assert isinstance(note.body, Note)
        got = await docs.get(note.id)
        assert got.body == Note(title="typed", rank=2)
        with pytest.raises(ValueError):
            await docs.index(body={"rank": 1})


@pytest.mark.asyncio
async def test_search_builder_and_filters():
    async with AsyncBeaverDB(":memory:") as db:
        docs = db.docs("notes")
        for id, body in [
            ("a0", {"title": "running fast", "meta": {"n": 1}}),
            ("a1", {"title": "walking slowly", "meta": {"n": 2}}),
            ("a2", {"title": "runner wins", "meta": {"n": 3}}),
        ]:
            await docs.index(id=id, body=body, fuzzy=True)

        hits = await docs.search("run")
        assert [hit.document.id for hit in hits] == ["a0"]
        assert hits[0].score is not None

        fuzzy = await docs.search("runni", fuzzy=True)
        assert [hit.document.id for hit in fuzzy] == ["a0", "a2"]
        assert all(hit.score and hit.score > 0 for hit in fuzzy)

        filtered = await docs.query().where(q("meta.n") >= 2).execute()
        assert [hit.document.id for hit in filtered] == ["a1", "a2"]
        assert all(hit.score is None for hit in filtered)

        sorted_hits = await docs.query().sort(**{"meta.n": "DESC"}).execute()
        assert [hit.document.id for hit in sorted_hits] == ["a2", "a1", "a0"]

        page = await docs.query().limit(1).offset(1).execute()
        assert [hit.document.id for hit in page] == ["a1"]

        combined = await docs.query().fts("run").where(q("meta.n") < 2).execute()
        assert [hit.document.id for hit in combined] == ["a0"]

        with pytest.raises(TypeError, match="Expression"):
            docs.query().where("meta.n == 1")

        with pytest.raises(ValueError, match="fts5"):
            await docs.search("what's this?")

        assert await docs.search("ru", fuzzy=True) == []


@pytest.mark.asyncio
async def test_signed_document_pagination():
    async with AsyncBeaverDB(":memory:") as db:
        docs = db.docs("notes")
        for n, title in enumerate(("alpha", "alpha", "beta", "alpha")):
            await docs.index(id=str(n), body={"title": title, "n": n}, fuzzy=True)

        def query():
            return docs.query().sort(n="ASC")

        for builder, expected in [
            (query().limit(-1), ["0", "1", "2", "3"]),
            (query().limit(-8).offset(1), ["1", "2", "3"]),
            (query().offset(1), ["0", "1", "2", "3"]),
            (query().limit(2).offset(-1), ["0", "1"]),
            (query().limit(0).offset(1), []),
            (query().limit(1).offset(1), ["1"]),
            (query().limit(1).limit(-1).offset(10).offset(2), ["2", "3"]),
            (query().limit(-1).offset(10), []),
            (query().fts("missing").limit(-1), []),
            (query().fuzzy("ab").limit(-1), []),
            (query().fts("alpha").where(q("n") > 0).limit(-1).offset(1), ["3"]),
        ]:
            assert [row.document.id for row in await builder.execute()] == expected

        hits = await docs.search("alpha", limit=-1, offset=1)
        assert len(hits) == 2
        assert all(hit.document.body["title"] == "alpha" for hit in hits)


@pytest.mark.asyncio
async def test_dump_and_load_both_formats(tmp_path):
    async with AsyncBeaverDB(tmp_path / "dump.db") as db:
        docs = db.docs("notes")
        await docs.index(
            id="a", body={"title": "alpha", "tags": ["x", "y"]}, fuzzy=True
        )
        await docs.index(id="b", body="plain string")

        envelope = await docs.dump()
        assert envelope["metadata"] == {
            "type": "Documents",
            "name": "notes",
            "count": 2,
        }
        assert envelope["items"][0] == {
            "id": "a",
            "body": {"title": "alpha", "tags": ["x", "y"]},
        }

        jsonl = io.StringIO()
        await docs.dump(jsonl, format="jsonl")
        assert [json.loads(line)["id"] for line in jsonl.getvalue().splitlines()] == [
            "a",
            "b",
        ]
        with pytest.raises(ValueError, match="JSONL"):
            await docs.dump(format="jsonl")
        with pytest.raises(ValueError, match="format"):
            await docs.dump(format="yaml")

        other = db.docs("other")
        for text, format in (
            (json.dumps(envelope), "json"),
            (jsonl.getvalue(), "jsonl"),
        ):
            await other.load(io.StringIO(text), format=format)
            assert await other.count() == 2
            assert (await other.get("a")).body["tags"] == ["x", "y"]
        await other.load(io.StringIO(json.dumps(envelope)), strategy="append")
        assert await other.count() == 2
        with pytest.raises(ValueError, match="strategy"):
            await other.load(io.StringIO("{}"), strategy="merge")

        # Load reindexes full text only; a fuzzy query finds nothing imported.
        assert [hit.document.id for hit in await other.search("alpha")] == ["a"]
        assert await other.search("alph", fuzzy=True) == []

        for payload, message in [
            ("[]", "object"),
            ('{"items": 1}', "items"),
            ('{"items": [{"id": "x"}]}', "body"),
            ('{"items": [{"body": {}}]}', "id"),
        ]:
            with pytest.raises(ValueError, match=message):
                await other.load(io.StringIO(payload))
        assert await other.count() == 2

        path = tmp_path / "notes.json"
        with open(path, "w", encoding="utf-8") as target:
            await docs.dump(target)
        assert json.loads(path.read_text(encoding="utf-8"))["metadata"]["count"] == 2


@pytest.mark.asyncio
async def test_batches_and_transaction_scope():
    async with AsyncBeaverDB(":memory:") as db:
        docs = db.docs("notes")
        async with docs.batched() as batch:
            batch.index(id="a", body={"title": "alpha"}, fuzzy=True)
            batch.index(id="b", body={"title": "beta"})
        assert await docs.count() == 2
        assert [hit.document.id for hit in await docs.search("alph", fuzzy=True)] == [
            "a"
        ]

        with pytest.raises(RuntimeError):
            async with docs.batched() as batch:
                batch.index(id="c", body={"title": "gamma"})
                raise RuntimeError("stop")
        assert await docs.count() == 2

        async with db.transaction() as tx:
            await db.docs("notes").index(id="d", body={"title": "delta"})
        assert await docs.count() == 3

        with pytest.raises(RuntimeError):
            async with db.transaction():
                await db.docs("notes").index(id="e", body={"title": "epsilon"})
                raise RuntimeError("roll back")
        assert await docs.count() == 3
        assert await docs.search("epsilon") == []


@pytest.mark.asyncio
async def test_released_file_round_trip(tmp_path):
    path = tmp_path / "released.db"
    raw = sqlite3.connect(path)
    raw.executescript(
        """
        CREATE TABLE __beaver_documents__(
            collection TEXT NOT NULL, item_id TEXT NOT NULL, data TEXT NOT NULL,
            PRIMARY KEY (collection, item_id));
        CREATE VIRTUAL TABLE __beaver_fts_index__ USING fts5(
            collection, item_id, field_path, field_content, tokenize = 'porter');
        CREATE TABLE __beaver_trigrams__(
            collection TEXT NOT NULL, item_id TEXT NOT NULL, trigram TEXT NOT NULL,
            PRIMARY KEY (collection, item_id, trigram));
        CREATE INDEX idx_trigram_lookup ON __beaver_trigrams__ (collection, trigram);
        INSERT INTO __beaver_documents__ VALUES
            ('notes', 'a', '{"title": "alpha"}'),
            ('notes', 'b', '{"title": "beta"}');
        INSERT INTO __beaver_fts_index__(collection, item_id, field_path, field_content)
            VALUES ('notes', 'a', 'title', 'alpha'), ('notes', 'b', 'title', 'beta');
        INSERT INTO __beaver_trigrams__(collection, item_id, trigram) VALUES
            ('notes', 'a', 'alp'), ('notes', 'a', 'lph'), ('notes', 'a', 'pha');
        PRAGMA user_version = 1;
        """
    )
    raw.commit()
    raw.close()

    async with AsyncBeaverDB(path) as db:
        docs = db.docs("notes")
        assert await docs.count() == 2
        assert [hit.document.id for hit in await docs.search("alpha")] == ["a"]
        assert [hit.document.id for hit in await docs.search("alph", fuzzy=True)] == [
            "a"
        ]
        await docs.index(id="c", body={"title": "gamma"}, fuzzy=True)

    raw = sqlite3.connect(path)
    assert raw.execute("SELECT count(*) FROM __beaver_documents__").fetchone() == (3,)
    assert raw.execute(
        "SELECT field_content FROM __beaver_fts_index__ WHERE item_id='c'"
    ).fetchone() == ("gamma",)
    assert raw.execute(
        "SELECT count(*) FROM __beaver_trigrams__ WHERE item_id='c'"
    ).fetchone() == (3,)
    raw.close()
