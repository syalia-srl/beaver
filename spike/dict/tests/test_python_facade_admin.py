import asyncio
import json
import secrets

import pytest
from pydantic import create_model

from beaver_spike import (
    AsyncBeaverDB,
    AsyncSketchBatch,
    AsyncBeaverVectors,
    Secret,
    VectorHit,
    q,
)
from beaver_spike.indexing import FieldIndex, QueryPlan
from beaver_spike.security import Cipher


@pytest.mark.asyncio
async def test_index_reports_follow_transaction_and_persist(tmp_path):
    path = tmp_path / "indexes.db"
    async with AsyncBeaverDB(path) as db:
        assert await db.indexes() == {}
        audit = db.log("audit", indexed=["actor"])
        await audit.log({"actor": "fixture"})
        try:
            async with db.transaction():
                pending = db.log("pending", indexed=["action"])
                await pending.log({"action": "fixture"})
                reports = await db.indexes()
                assert list(reports) == [("log", "audit"), ("log", "pending")]
                assert reports["log", "pending"] == await pending.indexes()
                raise RuntimeError("roll back fixture")
        except RuntimeError as exc:
            assert str(exc) == "roll back fixture"
        assert await db.indexes() == {("log", "audit"): await audit.indexes()}
        assert (await db.indexes())["log", "audit"] == [
            FieldIndex("actor", True, False, 1)
        ]
        await audit.reindex()
        assert (await audit.explain([q().actor == "fixture"])).indexed == ["actor"]
        assert isinstance(await audit.explain([]), QueryPlan)
    async with AsyncBeaverDB(path) as reopened:
        assert await reopened.indexes() == {
            ("log", "audit"): [FieldIndex("actor", True, True, 1)]
        }


@pytest.mark.asyncio
async def test_pubsub_engine_uses_native_channels(tmp_path):
    path = tmp_path / "channels.db"
    async with AsyncBeaverDB(path) as db, AsyncBeaverDB(path) as publisher:
        channel = publisher.channel("audit")
        await channel.publish({"previous": True})
        engine = await db.pubsub_engine()
        assert engine is await db.pubsub_engine()
        left = engine.subscribe("audit")
        right = engine.subscribe("audit")
        await channel.publish({"current": True})
        for queue in (left, right):
            message = await asyncio.wait_for(queue.get(), 5)
            assert message.channel == "audit"
            assert json.loads(message.payload) == {"current": True}
        engine.unsubscribe("audit", left)
        async with db.transaction():
            with pytest.raises(RuntimeError, match="inside an open transaction"):
                engine.subscribe("audit")
        await channel.publish({"after": True})
        message = await asyncio.wait_for(right.get(), 5)
        assert json.loads(message.payload) == {"after": True}
        assert left.empty()
    async with db:
        assert await db.pubsub_engine() is not engine


@pytest.mark.asyncio
async def test_secret_values_round_trip_across_installed_versions():
    ReleasedSecret = pytest.importorskip("beaver").Secret
    ReleasedCipher = pytest.importorskip("beaver.security").Cipher

    candidate, incorrect = secrets.token_urlsafe(), secrets.token_urlsafe()
    released = create_model("Released", password=(ReleasedSecret, ...))
    current = create_model("Current", password=(Secret, ...))
    old = released(password=ReleasedSecret(candidate))
    new = current(password=Secret(candidate))
    assert current.model_validate_json(old.model_dump_json()).password.verify(candidate)
    assert released.model_validate_json(new.model_dump_json()).password == candidate
    assert not new.password.verify(incorrect)
    assert not Secret(hash="?", salt="?").verify(candidate)
    assert set(new.password.model_dump()) == {"hash", "salt"}
    assert str(new.password) == "********"
    assert candidate not in repr(new.password)
    async with AsyncBeaverDB(":memory:") as db:
        accounts = db.dict("accounts", model=current)
        await accounts.set("synthetic", new)
        assert (await accounts.get("synthetic")).password == candidate

    cipher = Cipher(candidate)
    released_cipher = ReleasedCipher(candidate, cipher.salt)
    assert cipher.decrypt(released_cipher.encrypt(b"fixture")) == b"fixture"
    assert released_cipher.decrypt(cipher.encrypt(b"fixture")) == b"fixture"


def test_c12_star_exports():
    namespace = {}
    exec("from beaver_spike import *", namespace)
    assert namespace["AsyncBeaverVectors"] is AsyncBeaverVectors
    assert namespace["AsyncSketchBatch"] is AsyncSketchBatch
    assert namespace["VectorHit"] is VectorHit
