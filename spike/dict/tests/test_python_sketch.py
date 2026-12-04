"""Sketches through the installed wheel."""

import asyncio
import sqlite3

import pytest

from beaver import AsyncBeaverDB, AsyncBeaverSketch


def _row(path, name):
    with sqlite3.connect(path) as raw:
        return raw.execute(
            "SELECT capacity, error_rate, data FROM __beaver_sketches__ WHERE name = ?",
            (name,),
        ).fetchone()


def test_factory_shape_and_validation(tmp_path):
    db = AsyncBeaverDB(tmp_path / "shape.db")
    with pytest.raises(TypeError, match="name"):
        db.sketch(1)
    with pytest.raises(ValueError, match="nonempty"):
        db.sketch("")
    with pytest.raises(ValueError, match="encoding"):
        db.sketch("x", encoding="protobuf")
    sketch = db.sketch("seen")
    assert isinstance(sketch, AsyncBeaverSketch)
    assert sketch.name == "seen"


@pytest.mark.asyncio
async def test_membership_and_count_survive_a_reopen(tmp_path):
    path = tmp_path / "ids.db"
    async with AsyncBeaverDB(path) as db:
        seen = db.sketch("seen", capacity=100_000)
        await seen.add("<1@mail.example>")
        assert await seen.contains("<1@mail.example>")
        assert not await seen.contains("<2@mail.example>")
        await seen.flush()

    async with AsyncBeaverDB(path) as db:
        seen = db.sketch("seen", capacity=100_000)
        assert await seen.contains("<1@mail.example>")
        assert 0 < await seen.count() < 5


@pytest.mark.asyncio
async def test_a_counter_needs_no_filter(tmp_path):
    async with AsyncBeaverDB(tmp_path / "count.db") as db:
        senders = db.sketch("senders", count=0.01)
        await senders.add_many(["ana", "ben", "ana", "cara"])
        assert 2 <= await senders.count() <= 5
        with pytest.raises(ValueError, match="no membership"):
            await senders.contains("ana")
        stats = await senders.stats()
        assert stats["bloom"]["bits"] == 0
        assert stats["hll"]["p"] >= 4


@pytest.mark.asyncio
async def test_canonical_json_is_an_encoding_choice(tmp_path):
    async with AsyncBeaverDB(tmp_path / "json.db") as db:
        models = db.sketch("models", capacity=10_000, encoding="json")
        await models.add({"b": 1, "a": 2})
        assert await models.contains({"a": 2, "b": 1})

        raw = db.sketch("raw", capacity=10_000)
        with pytest.raises(TypeError, match="encoding='json'"):
            await raw.add({"a": 1})


@pytest.mark.asyncio
async def test_clear_deletes_what_it_said_it_would(tmp_path):
    path = tmp_path / "clear.db"
    async with AsyncBeaverDB(path) as db:
        seen = db.sketch("seen", capacity=10_000)
        await seen.add("a")
        await seen.flush()
        await seen.clear()
        assert not await seen.contains("a")
        assert await seen.count() == 0

    async with AsyncBeaverDB(path) as db:
        seen = db.sketch("seen", capacity=10_000)
        assert not await seen.contains("a")


@pytest.mark.asyncio
async def test_merge_is_the_union(tmp_path):
    async with AsyncBeaverDB(tmp_path / "merge.db") as db:
        left = db.sketch("left", capacity=50_000)
        right = db.sketch("right", capacity=50_000)
        await left.add("left-item")
        await right.add("right-item")
        await left.merge(right)
        assert await left.contains("left-item")
        assert await left.contains("right-item")
        assert await right.contains("right-item")


@pytest.mark.asyncio
async def test_explicit_options_that_differ_are_refused(tmp_path):
    async with AsyncBeaverDB(tmp_path / "opts.db") as db:
        small = db.sketch("seen", capacity=1_000)
        await small.add("a")
        await small.flush()
        other = db.sketch("seen", capacity=2_000)
        with pytest.raises(ValueError, match="different options"):
            await other.contains("a")


@pytest.mark.asyncio
async def test_error_rate_only_mismatch_preserves_the_native_row(tmp_path):
    path = tmp_path / "rate-mismatch.db"
    async with AsyncBeaverDB(path) as db:
        seen = db.sketch("seen", capacity=50_000, error_rate=0.005)
        await seen.add("member")
        await seen.flush()
    before = _row(path, "seen")
    assert before is not None
    assert len(before[2]) > 64

    async with AsyncBeaverDB(path) as db:
        # Every read and write refuses the other rate before touching the
        # row; only the clear used to delete it.
        actions = [
            lambda sketch: sketch.contains("member"),
            lambda sketch: sketch.count(),
            lambda sketch: sketch.add("refused"),
            lambda sketch: sketch.clear(),
        ]
        for action in actions:
            wrong = db.sketch("seen", capacity=50_000, error_rate=0.02)
            with pytest.raises(ValueError, match="different options"):
                await action(wrong)
            assert _row(path, "seen") == before

        # An invalid rate is not a shape to build either, and it must fail
        # before the DELETE rather than after it.
        invalid = db.sketch("seen", capacity=50_000, error_rate=2.0)
        with pytest.raises(ValueError, match="membership error"):
            await invalid.clear()
        assert _row(path, "seen") == before

        same = db.sketch("seen", capacity=50_000, error_rate=0.005)
        assert await same.contains("member") is True


@pytest.mark.asyncio
async def test_clear_without_explicit_options_keeps_the_stored_rate(tmp_path):
    path = tmp_path / "omitted-clear.db"
    async with AsyncBeaverDB(path) as db:
        seen = db.sketch("seen", capacity=50_000, error_rate=0.005)
        await seen.add("member")
        await seen.flush()

    async with AsyncBeaverDB(path) as db:
        # No capacity, membership or count: the stored shape is adopted, and
        # clear must reset to that shape instead of the 1% default.
        omitted = db.sketch("seen")
        await omitted.clear()
        await omitted.add("after")
        stats = await omitted.stats()
        assert stats["bloom"]["membership_error"] == pytest.approx(0.005)
        assert stats["hll"]["error"] == pytest.approx(0.005)

    async with AsyncBeaverDB(path) as db:
        same = db.sketch("seen", capacity=50_000, error_rate=0.005)
        assert await same.contains("after") is True


@pytest.mark.asyncio
async def test_concurrent_first_materialization_keeps_one_shape(tmp_path):
    path = tmp_path / "first-materialization.db"
    winner_rate = None
    winner_member = None
    async with AsyncBeaverDB(path) as db:
        first = db.sketch("seen", capacity=50_000, error_rate=0.005)
        second = db.sketch("seen", capacity=50_000, error_rate=0.02)
        members = ("first-member", "second-member")
        results = await asyncio.gather(
            first.add(members[0]), second.add(members[1]), return_exceptions=True
        )
        errors = [result for result in results if isinstance(result, Exception)]
        assert len(errors) == 1, results
        assert isinstance(errors[0], ValueError)
        assert "different options" in str(errors[0])
        winner_rate, winner_member = (
            (0.005, members[0]) if results[0] is None else (0.02, members[1])
        )

    async with AsyncBeaverDB(path) as db:
        row = _row(path, "seen")
        assert row is not None
        assert abs(row[1] - winner_rate) < 1e-9
        seen = db.sketch("seen", capacity=50_000, error_rate=winner_rate)
        assert await seen.contains(winner_member) is True
        assert await seen.count() >= 1


@pytest.mark.asyncio
async def test_pending_is_reported_and_flush_writes(tmp_path):
    async with AsyncBeaverDB(tmp_path / "pending.db") as db:
        seen = db.sketch("seen", capacity=10_000)
        await seen.add("a")
        stats = await seen.stats()
        assert stats["pending"] == 1
        assert stats["exists"] is False
        await seen.flush()
        stats = await seen.stats()
        assert stats["pending"] == 0
        assert stats["exists"] is True
        assert stats["revision"] == 1
        assert stats["bytes"] > 64


@pytest.mark.asyncio
async def test_a_sketch_joins_a_transaction_and_a_rollback_discards_it(tmp_path):
    path = tmp_path / "tx.db"
    async with AsyncBeaverDB(path) as db:
        async with db.transaction():
            seen = db.sketch("seen", capacity=10_000)
            await seen.add("committed")
            await seen.flush()
            assert await seen.contains("committed")

        with pytest.raises(RuntimeError, match="roll back"):
            async with db.transaction():
                seen = db.sketch("seen", capacity=10_000)
                await seen.add("discarded")
                await seen.flush()
                assert await seen.contains("discarded")
                raise RuntimeError("roll back")

    async with AsyncBeaverDB(path) as db:
        seen = db.sketch("seen", capacity=10_000)
        assert await seen.contains("committed")
        assert not await seen.contains("discarded")
        assert 1 <= await seen.count() <= 2


async def test_error_rate_is_the_alias_for_both_dials(tmp_path):
    async with AsyncBeaverDB(tmp_path / "alias.db") as db:
        old = db.sketch("old", capacity=10_000, error_rate=0.02)
        await old.add("a")
        stats = await old.stats()
        assert stats["bloom"]["membership_error"] == pytest.approx(0.02)
        assert stats["hll"]["error"] == pytest.approx(0.02)
        with pytest.raises(ValueError, match="either error_rate"):
            db.sketch("both", membership=0.01, error_rate=0.02)


@pytest.mark.asyncio
async def test_batched_flushes_in_one_call(tmp_path):
    async with AsyncBeaverDB(tmp_path / "batch.db") as db:
        seen = db.sketch("batched", capacity=10_000)
        async with seen.batched() as batch:
            for index in range(500):
                batch.add(f"id-{index}")
            assert len(batch) == 500
        await seen.flush()
        assert await seen.contains("id-0")
        assert await seen.contains("id-499")
        assert 400 <= await seen.count() <= 600

        lost = db.sketch("lost", capacity=10_000)
        with pytest.raises(RuntimeError):
            async with lost.batched() as batch:
                batch.add("never-written")
                raise RuntimeError("roll back")
        assert not await lost.contains("never-written")


@pytest.mark.asyncio
async def test_batched_rejects_an_item_the_sketch_cannot_hash(tmp_path):
    async with AsyncBeaverDB(tmp_path / "batch-raw.db") as db:
        raw = db.sketch("raw", capacity=10_000)
        with pytest.raises(TypeError, match="encoding='json'"):
            async with raw.batched() as batch:
                batch.add({"a": 1})


def _forms():
    for encoding in ("raw", "json"):
        for dials in (
            {"capacity": 1000},
            {"capacity": 1000, "membership": 0.01},
            {"count": 0.01},
        ):
            yield dict(dials, encoding=encoding)


def _item(options, label):
    return {"item": label} if options["encoding"] == "json" else label


async def _peer(path):
    import asyncio
    import sys

    async with AsyncBeaverDB(path) as db:
        for i, options in enumerate(_forms()):
            await db.sketch(f"seen-{i}", **options).add(_item(options, "child"))
        print("pending", flush=True)
        assert await asyncio.to_thread(sys.stdin.readline) == "flush\n"
        for i, options in enumerate(_forms()):
            await db.sketch(f"seen-{i}", **options).flush()
        print("committed", flush=True)


@pytest.mark.asyncio
async def test_two_processes_flush_the_exact_union(tmp_path):
    import asyncio
    import sys

    path = tmp_path / "handoff.db"
    async with AsyncBeaverDB(path) as db:
        for i, options in enumerate(_forms()):
            await db.sketch(f"seen-{i}", **options).add(_item(options, "parent"))
        child = await asyncio.create_subprocess_exec(
            sys.executable,
            "-I",
            __file__,
            str(path),
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
        )
        try:
            assert await asyncio.wait_for(child.stdout.readline(), 15) == b"pending\n"
            for i, options in enumerate(_forms()):
                await db.sketch(f"seen-{i}", **options).flush()
            child.stdin.write(b"flush\n")
            await child.stdin.drain()
            assert await asyncio.wait_for(child.stdout.readline(), 15) == b"committed\n"
            assert await asyncio.wait_for(child.wait(), 15) == 0
        finally:
            if child.returncode is None:
                child.kill()
                await child.wait()

    async with AsyncBeaverDB(path) as reopened:
        for i, options in enumerate(_forms()):
            oracle = reopened.sketch(f"oracle-{i}", **options)
            await oracle.add_many(
                [_item(options, label) for label in ("parent", "child")]
            )
            actual = reopened.sketch(f"seen-{i}", **options)
            assert await actual.to_bytes() == await oracle.to_bytes(), options


@pytest.mark.asyncio
@pytest.mark.parametrize("method_name", ["flush", "close"])
@pytest.mark.parametrize("options", list(_forms()))
async def test_cancelled_flush_and_close_can_retry(tmp_path, method_name, options):
    import asyncio
    import sqlite3

    path = tmp_path / "cancel.db"
    db = await AsyncBeaverDB(path).connect()
    sketch = db.sketch("seen", **options)
    labels = ["pending"]
    try:
        await sketch.add(_item(options, labels[0]))
        with sqlite3.connect(path) as held:
            held.execute("BEGIN IMMEDIATE")
            method = sketch.flush if method_name == "flush" else db.close
            with pytest.raises(TimeoutError):
                await asyncio.wait_for(method(), 0.1)
            held.rollback()
        assert (await sketch.stats())["pending"] == 1
        if method_name == "flush":
            await sketch.flush()
            labels.append("at-close")
            await sketch.add(_item(options, labels[-1]))
        await db.close()
        async with AsyncBeaverDB(path) as reopened:
            oracle = reopened.sketch("oracle", **options)
            await oracle.add_many([_item(options, label) for label in labels])
            assert await reopened.sketch("seen").to_bytes() == await oracle.to_bytes()
    finally:
        await db.close()


@pytest.mark.asyncio
async def test_close_retries_only_the_uncommitted_sketch(tmp_path):
    import sqlite3

    path = tmp_path / "partial-close.db"
    db = await AsyncBeaverDB(path).connect()
    sketches = {name: db.sketch(name, capacity=1000) for name in ("a", "b")}
    for sketch in sketches.values():
        await sketch.add("before-close")
    with sqlite3.connect(path) as sql:
        sql.execute(
            """
            CREATE TRIGGER reject_second BEFORE INSERT ON __beaver_sketches__
            WHEN EXISTS (SELECT 1 FROM __beaver_sketches__)
            BEGIN SELECT RAISE(ABORT, 'second sketch failed'); END
        """
        )
        with pytest.raises(Exception, match="second sketch failed"):
            await db.close()
        [(committed,)] = sql.execute("SELECT name FROM __beaver_sketches__")
        failed = next(name for name in sketches if name != committed)
        assert (await sketches[committed].stats())["pending"] == 0
        assert (await sketches[failed].stats())["pending"] == 1
        sql.execute("DROP TRIGGER reject_second")
    async with AsyncBeaverDB(path) as peer:
        await peer.sketch(committed).clear()
        peer_sketch = peer.sketch(failed, capacity=1000)
        await peer_sketch.add("peer")
        await peer_sketch.flush()
    await sketches[failed].add("after-failure")
    await db.close()
    async with AsyncBeaverDB(path) as reopened:
        assert not (await reopened.sketch(committed).stats())["exists"]
        oracle = reopened.sketch("oracle", capacity=1000)
        await oracle.add_many(["before-close", "peer", "after-failure"])
        assert await reopened.sketch(failed).to_bytes() == await oracle.to_bytes()


@pytest.mark.asyncio
async def test_close_drains_an_add_already_using_the_native_handle(
    tmp_path, monkeypatch
):
    import asyncio

    from beaver import SessionClosedError

    path = tmp_path / "concurrent-close.db"
    db = await AsyncBeaverDB(path).connect()
    sketch = db.sketch("seen", capacity=1000)
    admitted = asyncio.Event()
    release = asyncio.Event()
    native = sketch._handle()

    class PausedHandle:
        async def add_many(self, items):
            admitted.set()
            await release.wait()
            await native.add_many(items)

    with monkeypatch.context() as patch:
        patch.setattr(sketch, "_handle", PausedHandle)
        add = asyncio.create_task(sketch.add_many(["in-flight"]))
        await admitted.wait()
        close = asyncio.create_task(db.close())
        await asyncio.sleep(0)
        try:
            with pytest.raises(SessionClosedError):
                await db.sketch("late").add("rejected")
            assert not close.done()
        finally:
            release.set()
            await asyncio.gather(add, close)
    async with AsyncBeaverDB(path) as reopened:
        assert await reopened.sketch("seen").contains("in-flight")


if __name__ == "__main__":
    import asyncio
    import sys

    asyncio.run(_peer(sys.argv[1]))
