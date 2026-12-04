import asyncio
import base64
import json
import secrets
import sqlite3
from pathlib import Path

import pytest
from pydantic import create_model

import reference25

from beaver import (
    AsyncBeaverDB,
    AsyncSketchBatch,
    AsyncBeaverVectors,
    Secret,
    VectorHit,
    q,
)
from beaver.indexing import FieldIndex, QueryPlan
from beaver.security import Cipher

OPS = Path(__file__).with_name("released25_ops.py")
needs_25 = pytest.mark.skipif(
    reference25.interpreter() is None,
    reason="the differential lane needs an interpreter with beaver-db==2.5.0",
)


def released(*arguments):
    return json.loads(reference25.run(OPS, *arguments))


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


@needs_25
@pytest.mark.asyncio
async def test_secret_values_round_trip_across_installed_versions(tmp_path):
    candidate, incorrect = secrets.token_urlsafe(), secrets.token_urlsafe()
    current = create_model("Current", password=(Secret, ...))
    new = current(password=Secret(candidate))
    assert not new.password.verify(incorrect)
    assert (new.password == "\ud800") is False
    assert not Secret(hash="?", salt="?").verify(candidate)
    assert set(new.password.model_dump()) == {"hash", "salt"}
    assert str(new.password) == "********"
    assert candidate not in repr(new.password)
    async with AsyncBeaverDB(":memory:") as db:
        accounts = db.dict("accounts", model=current)
        await accounts.set("synthetic", new)
        assert (await accounts.get("synthetic")).password == candidate

    cipher = Cipher(candidate)
    request = tmp_path / "secret-request.json"
    request.write_text(
        json.dumps(
            {
                "secret": candidate,
                "candidate_json": new.model_dump_json(),
                "salt_b64": base64.b64encode(cipher.salt).decode(),
                "candidate_cipher_b64": base64.b64encode(
                    cipher.encrypt(b"fixture")
                ).decode(),
            }
        )
    )
    bridged = released("secret-bridge", request)
    assert bridged["accepted_candidate_json"] is True
    assert current.model_validate_json(bridged["released_json"]).password.verify(
        candidate
    )
    assert (
        cipher.decrypt(base64.b64decode(bridged["released_cipher_b64"])) == b"fixture"
    )


def test_c12_star_exports():
    namespace = {}
    exec("from beaver import *", namespace)
    assert namespace["AsyncBeaverVectors"] is AsyncBeaverVectors
    assert namespace["AsyncSketchBatch"] is AsyncSketchBatch
    assert namespace["VectorHit"] is VectorHit


@needs_25
@pytest.mark.asyncio
async def test_failed_first_projection_rolls_back_on_both_installed_versions(tmp_path):
    released_path = tmp_path / "released.db"
    assert released("failed-projection", released_path)["ok"] is True

    path = tmp_path / "candidate.db"
    from beaver.indexing import UnindexableFieldError

    async with AsyncBeaverDB(path) as db:
        audit = db.log("audit", indexed=["details.actor"])
        with pytest.raises(UnindexableFieldError) as failure:
            await audit.log({"details": {"actor": []}}, timestamp=2.0)
        assert isinstance(failure.value, TypeError)
        assert failure.value.kind == "log"
        assert failure.value.name == "audit"
        assert float(failure.value.item_key) == 2.0
        assert failure.value.field == "details.actor"
        assert failure.value.value_type == "list"
        assert await audit.count() == 0
    async with AsyncBeaverDB(path, read_only=True) as db:
        assert await db.indexes() == {}


@pytest.mark.asyncio
async def test_pubsub_restart_and_close_with_peer_publish(tmp_path):
    from beaver import SessionClosedError

    path = tmp_path / "restart.db"
    async with AsyncBeaverDB(path) as peer:
        db = await AsyncBeaverDB(path).connect()
        channel = peer.channel("audit")
        engine = await db.pubsub_engine()
        left, right = (engine.subscribe("audit") for _ in range(2))

        previous = list(engine._listeners.values())
        await engine.stop()
        for subscription, task in previous:
            assert task.done()
            with pytest.raises(ValueError, match="subscription is closed"):
                await subscription.next()
        assert await db.pubsub_engine() is engine
        stopped_queue = engine.subscribe("audit")
        await channel.publish("while stopped")
        assert stopped_queue.empty()
        engine.unsubscribe("audit", stopped_queue)
        await engine.start()
        stopping = asyncio.create_task(engine.stop())
        starting = asyncio.create_task(engine.start())
        await asyncio.gather(stopping, starting)
        for value in ("resumed", "restart barrier"):
            await channel.publish(value)
            for queue in (left, right):
                assert (
                    json.loads((await asyncio.wait_for(queue.get(), 5)).payload)
                    == value
                )

        previous = list(engine._listeners.values())
        closing = asyncio.create_task(db.close())
        # Scheduled behind close, while it is joining the delivery tasks.
        await asyncio.sleep(0)
        assert not closing.done()
        with pytest.raises(SessionClosedError):
            await db.pubsub_engine()
        with pytest.raises(SessionClosedError):
            await engine.start()
        with pytest.raises(SessionClosedError):
            engine.subscribe("audit")
        await channel.publish("during close")
        await closing
        assert not engine._listeners
        for subscription, task in previous:
            assert task.done()
            with pytest.raises(ValueError, match="subscription is closed"):
                await subscription.next()

        async with db:
            reopened = await db.pubsub_engine()
            assert reopened is not engine
            with pytest.raises(SessionClosedError):
                engine.subscribe("audit")
            queues = [reopened.subscribe("audit") for _ in range(2)]
            for value in ("after reopen", "fanout barrier"):
                await channel.publish(value)
                for queue in queues:
                    assert (
                        json.loads((await asyncio.wait_for(queue.get(), 5)).payload)
                        == value
                    )
            assert left.empty()
            assert right.empty()


@pytest.mark.asyncio
@pytest.mark.parametrize("sealed", [False, True])
async def test_old_read_only_channel_keeps_history_and_refuses_live(tmp_path, sealed):
    from beaver import BeaverIncompatibleSchemaError

    path = tmp_path / "pre-order.db"
    async with AsyncBeaverDB(path) as db:
        await db.channel("audit").publish("old")
    with sqlite3.connect(path) as sqlite:
        sqlite.executescript(
            """
            DROP TRIGGER beaver_pubsub_order_insert;
            DROP TRIGGER beaver_pubsub_order_delete;
            DROP TABLE __beaver_pubsub_order__;
            PRAGMA wal_checkpoint(TRUNCATE);
            """
        )
    before = path.read_bytes()
    async with AsyncBeaverDB(path, read_only=True, sealed=sealed) as db:
        channel = db.channel("audit")
        assert [event.payload for event in await channel.history()] == ["old"]
        engine = await db.pubsub_engine()
        message = "open the file writable first"
        with pytest.raises(BeaverIncompatibleSchemaError, match=message):
            engine.subscribe("audit")
        with pytest.raises(BeaverIncompatibleSchemaError, match=message):
            await anext(channel.listen())
    assert path.read_bytes() == before


@pytest.mark.asyncio
async def test_sync_registration_reads_committed_boundary_during_write_lease(tmp_path):
    async with AsyncBeaverDB(tmp_path / "lease-boundary.db") as db:
        channel = db.channel("audit")
        engine = await db.pubsub_engine()
        await channel.publish("before")

        async def register():
            return engine.subscribe("audit")

        async with db.transaction():
            await channel.publish("pending")
            queue = await asyncio.create_task(register())
            assert queue.empty()

        message = await asyncio.wait_for(queue.get(), 2)
        assert json.loads(message.payload) == "pending"
        assert queue.empty()
