"""Focused tests for the released log surface of the installed wheel."""

import asyncio
import io
import json
import math
import os
import sqlite3
import subprocess
import sys
import time
from contextlib import closing
from pathlib import Path

import pytest
from pydantic import BaseModel, ValidationError

from beaver_spike import (
    AsyncBeaverDB,
    FieldIndex,
    Filter,
    LogEntry,
    QueryPlan,
    SessionClosedError,
    TransactionTimeoutError,
    q,
)

from beaver_spike.indexing import UnindexableFieldError

pytestmark = pytest.mark.asyncio


class Event(BaseModel):
    kind: str
    rank: int
    tags: list[str] = []


async def test_factory_validation_defaults_and_queries():
    db = AsyncBeaverDB(":memory:")
    with pytest.raises(TypeError, match="name"):
        db.log(123)
    with pytest.raises(ValueError, match="nonempty"):
        db.log("")
    with pytest.raises(TypeError, match="indexed"):
        db.log("events", indexed="kind")
    with pytest.raises(TypeError, match="indexed"):
        db.log("events", indexed=[1])
    log = db.log("events", Event, [])
    with pytest.raises(SessionClosedError):
        await log.count()
    async with db:
        before = time.time()
        await log.log({"kind": "start", "rank": 1})
        await log.log(Event(kind="zero", rank=2), timestamp=0)
        await log.log(Event(kind="past", rank=3), timestamp=1.0)
        entries = await log.range()
        assert [entry.data.kind for entry in entries] == ["past", "start", "zero"]
        assert entries[0].timestamp == 1.0
        assert entries[1].timestamp >= before
        assert entries[2].timestamp >= entries[1].timestamp
        for bad in (float("nan"), float("inf"), float("-inf")):
            with pytest.raises(ValueError):
                await log.log({"kind": "bad", "rank": 0}, timestamp=bad)
        assert await log.count() == 3

        assert (q(Event).rank >= 1) == Filter("rank", ">=", 1)
        assert (q("meta.rank") >= 2) == Filter("meta.rank", ">=", 2)
        assert q()._path == "" and q()._model is None
        assert await log.range(where=q(Event).kind == "past") == [
            LogEntry(1.0, Event(kind="past", rank=3))
        ]
        assert isinstance(await log.indexes(), list)
        plan = await log.explain([q("rank") >= 1])
        assert plan == QueryPlan([], ["rank"], 3)
        assert plan.indexed == [] and plan.scanned == ["rank"]
        assert await log.reindex() == 0
        await log.clear()
        assert await log.count() == 0


async def test_range_bounds_order_offsets_and_filter_semantics():
    async with AsyncBeaverDB(":memory:") as db:
        log = db.log("events")
        rows = [
            (1.0, {"rank": 1, "tag": "a", "meta": {"ok": True}}),
            (2.0, {"rank": 2, "tag": "b", "meta": {"ok": False}}),
            (3.0, {"rank": 3, "tag": "c"}),
            (4.0, {"rank": 4, "tag": 4}),
            (5.0, {"rank": 5, "tag": None}),
        ]
        for timestamp, data in rows:
            await log.log(data, timestamp=timestamp)
        assert [entry.timestamp for entry in await log.range()] == [1, 2, 3, 4, 5]
        assert [entry.timestamp for entry in await log.range(order="desc")] == [
            5,
            4,
            3,
            2,
            1,
        ]
        assert [entry.timestamp for entry in await log.range(start=2.0, end=4.0)] == [
            2,
            3,
            4,
        ]
        assert [
            entry.timestamp for entry in await log.range(offset=2, order="DESC")
        ] == [3, 2, 1]
        assert [
            entry.timestamp for entry in await log.range(limit=2, offset=1, order="ASC")
        ] == [2, 3]
        assert await log.range(start=0, end=0) == []
        for bad_order in ("sideways", ""):
            with pytest.raises(ValueError, match="order"):
                await log.range(order=bad_order)
        for bad_bound in (float("nan"), float("inf")):
            with pytest.raises(ValueError):
                await log.range(start=bad_bound)
            with pytest.raises(ValueError):
                await log.range(end=bad_bound)

        async def ids(*where):
            return [entry.data["rank"] for entry in await log.range(where=list(where))]

        assert await ids(q("rank") == 2) == [2]
        assert await ids(q("rank") != 2) == [1, 3, 4, 5]
        assert await ids(q("rank") > 3) == [4, 5]
        assert await ids(q("rank") >= 3) == [3, 4, 5]
        assert await ids(q("rank") < 2) == [1]
        assert await ids(q("rank") <= 2) == [1, 2]
        assert await ids(q("meta.ok") == True) == [1]  # noqa: E712
        assert await ids(q("meta.ok") == False) == [2]  # noqa: E712
        assert await ids(q("tag") == "b") == [2]
        assert await ids(q("tag") > "b") == [3]
        assert await ids(q("tag") < "b") == [1, 4]
        assert await ids(q("tag") == 4) == [4]
        assert await ids(q("tag") >= 4) == [1, 2, 3, 4]
        assert await ids(q("missing") == 1) == []
        assert await ids(q("meta.nope") == 1) == []
        assert await ids(q("tag") == None) == []  # noqa: E711
        assert await ids(q("rank") > 1, q("tag") == "c") == [3]
        for value in ([1], {"a": 1}):
            with pytest.raises(ValueError, match="scalar"):
                await log.range(where=[Filter("rank", "==", value)])
        with pytest.raises(ValueError, match="operator"):
            await log.range(where=[Filter("rank", "~", 1)])


async def test_index_reindex_explain_and_foreign_writer(tmp_path):
    path = tmp_path / "indexed.db"
    async with AsyncBeaverDB(path) as db:
        log = db.log("events", indexed=["rank", "meta.kind"])
        for timestamp in range(1, 5):
            await log.log(
                {
                    "rank": timestamp,
                    "meta": {"kind": "odd" if timestamp % 2 else "even"},
                },
                timestamp=float(timestamp),
            )
        indexes = {index.field: index for index in await log.indexes()}
        assert set(indexes) == {"rank", "meta.kind"}
        assert all(isinstance(index, FieldIndex) for index in indexes.values())
        assert not indexes["rank"].complete
        assert (await log.explain([q("rank") >= 2])).scanned == ["rank"]
        assert await log.reindex(["rank"]) == 4
        indexes = {index.field: index for index in await log.indexes()}
        assert indexes["rank"].complete and indexes["rank"].rows == 4
        assert not indexes["meta.kind"].complete
        plan = await log.explain([q("rank") >= 2])
        assert plan == QueryPlan(["rank"], [], 4)
        assert [
            entry.data["rank"]
            for entry in await log.range(where=[q("rank") >= 2], order="DESC")
        ] == [4, 3, 2]
        assert await log.reindex([]) == 4
        assert (await log.explain([q("meta.kind") == "odd"])).indexed == ["meta.kind"]

        with closing(sqlite3.connect(path)) as sql:
            sql.execute(
                "INSERT INTO __beaver_logs__ (log_name, timestamp, data) VALUES (?, ?, ?)",
                ("events", 9.0, json.dumps({"rank": 9, "meta": {"kind": "odd"}})),
            )
            sql.commit()
        assert [
            entry.data["rank"]
            for entry in await log.range(where=[q("rank") >= 2], order="DESC")
        ] == [9, 4, 3, 2]
        stale = await log.explain([q("rank") >= 2])
        assert stale.scanned == ["rank"] and stale.estimated_rows == 5
        assert all(not index.complete for index in await log.indexes())
        assert await log.reindex() == 5
        assert (await log.explain([q("rank") >= 2])).indexed == ["rank"]

        await db.log("events").log({"rank": 10}, timestamp=10.0)
        assert (await log.explain([q("rank") >= 2])).indexed == ["rank"]
        assert await log.reindex(["rank"]) == 6
        assert (await log.explain([q("rank") >= 2])).indexed == ["rank"]

    with closing(sqlite3.connect(path)) as sql:
        assert sql.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        assert sql.execute("PRAGMA user_version").fetchone() == (1,)
        rows = sql.execute(
            "SELECT count(*) FROM __beaver_logs__ WHERE log_name='events'"
        ).fetchone()[0]
        markers = sql.execute(
            "SELECT count(*) FROM __beaver_field_index__ "
            "WHERE kind='log' AND name='events' AND field=?",
            ("\0row",),
        ).fetchone()[0]
        assert rows == markers == 6


async def test_batched_monotonic_abort_failure_and_cancellation(tmp_path):
    path = tmp_path / "batched.db"
    async with AsyncBeaverDB(path) as db:
        log = db.log("events")
        await log.log({"id": 0}, timestamp=5.0)
        batch = log.batched()
        with pytest.raises(RuntimeError, match="discard"):
            async with batch:
                batch.log({"id": 1}, timestamp=1.0)
                raise RuntimeError("discard")
        assert await log.count() == 1
        async with batch:
            batch.log({"id": 1}, timestamp=1.0)
            batch.log({"id": 2}, timestamp=2.0)
            batch.log({"id": 3}, timestamp=3.0)
        entries = await log.range()
        assert [entry.data["id"] for entry in entries] == [0, 1, 2, 3]
        assert entries[1].timestamp == pytest.approx(5.000001)
        assert entries[2].timestamp == pytest.approx(5.000002)
        assert entries[3].timestamp == pytest.approx(5.000003)

        async with log.batched() as empty:
            pass
        with pytest.raises(ValidationError):
            async with db.log("typed", Event).batched() as typed_batch:
                typed_batch.log({"kind": "missing rank"})

        indexed = db.log("indexed", indexed=["rank"])
        await indexed.log({"rank": 1}, timestamp=1.0)
        before = await indexed.count()
        with pytest.raises(UnindexableFieldError, match="indexable"):
            async with indexed.batched() as invalid:
                invalid.log({"rank": 2}, timestamp=2.0)
                invalid.log({"rank": [3]}, timestamp=3.0)
        assert await indexed.count() == before
        assert [entry.data["rank"] for entry in await indexed.range()] == [1]

        # A batch waiting on another writer's lock is rolled back when canceled.
        first = AsyncBeaverDB(path)
        second = AsyncBeaverDB(path)
        await first.connect()
        await second.connect()
        try:
            holder = first.transaction()
            await holder.__aenter__()
            pending = asyncio.create_task(flush_batch(second.log("events")))
            await asyncio.sleep(0.05)
            assert not pending.done()
            pending.cancel()
            with pytest.raises(asyncio.CancelledError):
                await pending
        finally:
            await holder.__aexit__(None, None, None)
            await first.close()
            await second.close()
        await log.log({"id": 4}, timestamp=20.0)
        assert await log.count() == 5


async def flush_batch(log):
    async with log.batched() as batch:
        batch.log({"id": 99}, timestamp=30.0)


async def test_mixed_and_scoped_transactions(tmp_path):
    async with AsyncBeaverDB(tmp_path / "mixed.db") as db:
        log = db.log("events", indexed=["rank"])
        state = db.dict("state")
        rows = db.list("rows")
        queue = db.queue("jobs")
        async with db.transaction():
            await log.log({"rank": 1}, timestamp=1.0)
            await state.set("phase", "one")
            await rows.push("a")
            await queue.put("job", 1)
            async with db.transaction():
                await log.log({"rank": 2}, timestamp=2.0)
                await state.set("nested", True)
            assert await log.count() == 2
            with pytest.raises(UnindexableFieldError, match="indexable"):
                await log.log({"rank": [3]}, timestamp=3.0)
            await log.log({"rank": 4}, timestamp=4.0)
        assert await log.count() == 3
        assert await state.get("phase") == "one"
        assert await state.get("nested") is True
        assert [value async for value in rows] == ["a"]
        assert (await queue.peek()).data == "job"

        with pytest.raises(RuntimeError, match="rollback"):
            async with db.transaction():
                await log.log({"rank": 5}, timestamp=5.0)
                await state.set("phase", "two")
                raise RuntimeError("rollback")
        assert await log.count() == 3
        assert await state.get("phase") == "one"

        with closing(sqlite3.connect(tmp_path / "mixed.db")) as sql:
            assert (
                sql.execute(
                    "SELECT count(*) FROM __beaver_field_index__ "
                    "WHERE kind='log' AND name='events' AND field='rank'"
                ).fetchone()[0]
                == 3
            )

        handle = log
        await db.close()
        with pytest.raises(SessionClosedError):
            await handle.count()


async def test_dump_load_formats_timestamp_fidelity_and_extended_json(tmp_path):
    path = tmp_path / "exchange.db"
    async with AsyncBeaverDB(path) as db:
        log = db.log("events")
        timestamps = [1e-07, 1000.25, 1_700_000_000.1234567]
        for timestamp in timestamps:
            await log.log({"ts": timestamp}, timestamp=timestamp)
        document = await log.dump()
        assert document["metadata"] == {"type": "Log", "name": "events", "count": 3}
        assert [item["timestamp"] for item in document["items"]] == timestamps
        assert [item["data"] for item in document["items"]] == [
            {"ts": timestamp} for timestamp in timestamps
        ]
        output = io.StringIO()
        assert await log.dump(output, "json", indent=4) is None
        assert '\n    "metadata":' in output.getvalue()
        assert json.loads(output.getvalue())["items"] == document["items"]
        lines = io.StringIO()
        assert await log.dump(lines, "jsonl") is None
        assert [
            json.loads(line)["timestamp"] for line in lines.getvalue().splitlines()
        ] == timestamps

        target = db.log("copy")
        await target.log({"stale": True}, timestamp=0.5)
        await target.load(io.StringIO(output.getvalue()), "json", "overwrite")
        assert [(entry.timestamp, entry.data) for entry in await target.range()] == [
            (entry.timestamp, entry.data) for entry in await log.range()
        ]
        await target.load(io.StringIO(lines.getvalue()), "jsonl", "append")
        assert await target.count() == 6
        await target.load(io.StringIO(lines.getvalue()), "jsonl", "append")
        assert await target.count() == 9
        await target.load(io.StringIO("\n  \n"), "jsonl", "append")
        assert await target.count() == 9
        await target.load(
            io.StringIO('{"metadata":{},"items":[]}'), "json", "overwrite"
        )
        assert await target.count() == 0

        typed = db.log("typed", Event)
        await typed.log(Event(kind="a", rank=1), timestamp=1.0)
        typed_document = await typed.dump()
        assert typed_document["items"][0]["data"] == {
            "kind": "a",
            "rank": 1,
            "tags": [],
        }
        typed_copy = db.log("typed-copy", Event)
        await typed_copy.load(io.StringIO(json.dumps(typed_document)), "json")
        assert (await typed_copy.range())[0].data == Event(kind="a", rank=1)
        with pytest.raises(ValidationError):
            await db.log("typed", Event).log({"kind": "missing rank"})

        for payload in (
            "[]",
            '{"items":{}}',
            '{"items":[1]}',
            '{"items":[{"timestamp":1}]}',
        ):
            with pytest.raises(ValueError):
                await target.load(io.StringIO(payload), "json", "overwrite")
            assert await target.count() == 0
        with pytest.raises(ValueError, match="format"):
            await target.load(io.StringIO(""), "csv")
        with pytest.raises(ValueError, match="format"):
            await target.dump(io.StringIO(), "csv")
        with pytest.raises(ValueError, match="strategy"):
            await target.load(io.StringIO(""), "json", "merge")
        with pytest.raises(ValueError, match="requires fp"):
            await target.dump(format="jsonl")
        with pytest.raises(PermissionError, match="unavailable"):
            await target.load(BrokenInput(), "jsonl")
        with pytest.raises(OSError, match="unavailable"):
            await log.dump(BrokenOutput(), "jsonl")
        with pytest.raises(OSError):
            await log.dump(BrokenOutput(), "json")

        extended = db.log("extended")
        await extended.log({"nan": float("nan"), "inf": float("inf")}, timestamp=42.0)
        (entry,) = await extended.range()
        assert math.isnan(entry.data["nan"]) and math.isinf(entry.data["inf"])
        sink = io.StringIO()
        await extended.dump(sink, "jsonl")
        assert '"nan": NaN' in sink.getvalue()
        copy = db.log("extended-copy")
        await copy.load(io.StringIO(sink.getvalue()), "jsonl")
        (copied,) = await copy.range()
        assert math.isnan(copied.data["nan"]) and math.isinf(copied.data["inf"])


class BrokenInput:
    def read(self, size):
        raise PermissionError("stream unavailable")

    def __iter__(self):
        raise PermissionError("stream unavailable")


class BrokenOutput:
    def write(self, value):
        raise OSError("sink unavailable")


async def test_live_boundary_backdating_future_and_cancellation():
    async with AsyncBeaverDB(":memory:") as db:
        log = db.log("live")
        stream = log.live(0.005)
        waiter = asyncio.create_task(anext(stream))
        await asyncio.sleep(0.01)
        await log.log({"id": "past"}, timestamp=1.0)
        await log.log({"id": "future"}, timestamp=time.time() + 1000)
        entry = await asyncio.wait_for(waiter, 5)
        assert entry.data["id"] == "future"
        await log.log({"id": "backdated"}, timestamp=entry.timestamp - 1)
        await log.log({"id": "after"}, timestamp=entry.timestamp + 1)
        assert (await asyncio.wait_for(anext(stream), 5)).data["id"] == "after"
        await stream.aclose()

        stream = db.log("cancel-live").live(0.005)
        waiter = asyncio.create_task(anext(stream))
        await asyncio.sleep(0.01)
        waiter.cancel()
        with pytest.raises(asyncio.CancelledError):
            await waiter
        await stream.aclose()

        typed = db.log("typed-live", Event)
        cursor = typed._handle().live(0.005)
        assert cursor.is_cancelled() is False
        cursor.cancel()
        assert cursor.is_cancelled() is True
        assert await cursor.next_raw() is None
        assert await cursor.next_decoded(Event.model_validate_json) is None
        with pytest.raises(ValueError):
            typed._handle().live(-1)
        with pytest.raises(ValueError):
            typed._handle().live(float("nan"))
        with pytest.raises(ValueError, match="too large"):
            typed._handle().live(1e300)

        bad = db.log("typed-bad", Event)
        raw_cursor = bad._handle().live(0.005)
        boundary = time.time()
        await bad._handle().append_raw(
            json.dumps({"kind": "bad", "rank": [1]}), boundary + 10
        )
        with pytest.raises(ValidationError):
            await raw_cursor.next_decoded(Event.model_validate_json)

        good = db.log("typed-good", Event)
        good_cursor = good._handle().live(0.005)
        boundary = time.time()
        await good.log({"kind": "good", "rank": 7}, timestamp=boundary + 10)
        item = await good_cursor.next_decoded(Event.model_validate_json)
        assert item is not None and item[1] == Event(kind="good", rank=7)


async def test_live_stops_when_its_cursor_is_cancelled():
    async with AsyncBeaverDB(":memory:") as db:
        log = db.log("cancelled")
        cancelled = []

        class Cursor:
            async def next_decoded(self, decoder):
                return None

            def cancel(self):
                cancelled.append(True)

        class Handle:
            def live(self, interval):
                return Cursor()

        log._handle = lambda: Handle()
        assert [entry async for entry in log.live()] == []
        assert cancelled == [True]


async def test_direct_native_errors_streams_and_session_scope(tmp_path):
    async with AsyncBeaverDB(":memory:") as db:
        native = db._connected()
        with pytest.raises(ValueError, match="nonempty"):
            native.log("")
        with pytest.raises(TypeError):
            native.log("events", [1])
        log = native.log("raw")
        await log.append_raw('{"raw": true}', None)
        rows = await log.range_raw(None, None, None, None, "ASC", [])
        assert len(rows) == 1 and rows[0][1] == '{"raw": true}'
        assert isinstance(rows[0][0], float)
        await log.append_batch_raw([])
        with pytest.raises(ValueError, match="order"):
            await log.range_raw(None, None, None, None, "wrong", [])
        with pytest.raises(ValueError, match="operator"):
            await log.range_raw(None, None, None, None, "ASC", [("x", "~", "1")])
        with pytest.raises(ValueError):
            await log.range_raw(None, None, None, None, "ASC", [("x", "==", "{")])
        with pytest.raises(ValueError, match="too large"):
            await log.range_raw(None, None, None, 2**64 - 1, "ASC", [])
        with pytest.raises(ValueError, match="too large"):
            await log.range_raw(None, None, 2**64 - 1, None, "ASC", [])
        with pytest.raises(ValueError, match="format"):
            log.export_file("csv", tmp_path / "out")
        with pytest.raises(ValueError, match="strategy"):
            await log.import_stream("json", "merge", io.StringIO(""))
        with pytest.raises(ValueError, match="strategy"):
            await log.load_raw("merge", [])
        with pytest.raises(ValueError):
            await log.import_stream("json", "append", io.StringIO("{"))
        with pytest.raises(OSError):
            await log.export_file("json", tmp_path / "missing" / "out")

        exported = tmp_path / "export.json"
        await log.export_file("json", exported)
        assert json.loads(exported.read_text())["metadata"]["count"] == 1
        exported_lines = tmp_path / "export.jsonl"
        await log.export_file("jsonl", exported_lines)
        assert exported_lines.read_text().count("\n") == 1
        other = native.log("other")
        await other.import_stream(
            "json", "overwrite", io.StringIO(exported.read_text())
        )
        assert await other.count() == 1
        await other.import_stream(
            "jsonl", "append", io.StringIO(exported_lines.read_text())
        )
        assert await other.count() == 2

        native_indexed = native.log("indexed", ["rank"])
        await native_indexed.append_raw('{"rank": 1}', 1.0)
        await native_indexed.reindex(None)
        plan = await native_indexed.explain([("rank", ">=", "1")])
        assert plan[0] == ["rank"]

        tx = await native.transaction(True)
        scoped = tx.log("scoped")
        await scoped.append_raw('{"in": "tx"}', 1.0)
        await tx.finish(False)
        with pytest.raises(SessionClosedError):
            await scoped.count()


async def test_external_sqlite_lock_deadline_and_cancel(tmp_path):
    path = tmp_path / "external.db"
    async with AsyncBeaverDB(path) as db:
        log = db.log("shared")
        await log.log({"seed": True}, timestamp=1.0)
        script = """
import sqlite3
import sys
with sqlite3.connect(sys.argv[1]) as connection:
    connection.execute("BEGIN IMMEDIATE")
    print("locked", flush=True)
    sys.stdin.read()
"""
        blocker = await asyncio.create_subprocess_exec(
            sys.executable,
            "-c",
            script,
            str(path),
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
        )
        try:
            assert await asyncio.wait_for(blocker.stdout.readline(), 5) == b"locked\n"
            with pytest.raises(TransactionTimeoutError):
                async with db.transaction(timeout=0.05):
                    pytest.fail("entered despite an external write lock")
            pending = asyncio.create_task(log.log({"canceled": True}, timestamp=2.0))
            await asyncio.sleep(0.05)
            assert not pending.done()
            pending.cancel()
            with pytest.raises(asyncio.CancelledError):
                await pending
        finally:
            blocker.stdin.close()
            assert await asyncio.wait_for(blocker.wait(), 5) == 0
        await log.log({"after": True}, timestamp=3.0)
        assert [entry.data for entry in await log.range()] == [
            {"seed": True},
            {"after": True},
        ]


async def test_killed_writer_rolls_back_and_reopens(tmp_path):
    path = tmp_path / "killed.db"
    async with AsyncBeaverDB(path) as db:
        log = db.log("shared", indexed=["rank"])
        await log.log({"rank": 0}, timestamp=1.0)
        assert await log.reindex() == 1
        child = await asyncio.create_subprocess_exec(
            sys.executable,
            os.path.abspath(__file__),
            "lock",
            str(path),
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            env=dict(os.environ, PYTHONUNBUFFERED="1"),
        )
        try:
            assert await asyncio.wait_for(child.stdout.readline(), 10) == b"locked\n"
        finally:
            child.kill()
            assert await child.wait() < 0
    with closing(sqlite3.connect(path)) as sql:
        assert sql.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        assert sql.execute(
            "SELECT count(*) FROM __beaver_logs__ WHERE log_name='shared'"
        ).fetchone() == (1,)
        assert sql.execute(
            "SELECT count(*) FROM __beaver_field_index__ "
            "WHERE kind='log' AND name='shared'"
        ).fetchone() == (2,)
    async with AsyncBeaverDB(path) as reopened:
        log = reopened.log("shared", indexed=["rank"])
        assert [entry.data["rank"] for entry in await log.range()] == [0]
        assert await log.reindex() == 1


async def test_equal_timestamp_python_writers(tmp_path):
    path = tmp_path / "writers.db"
    async with AsyncBeaverDB(path) as db:
        await db.log("shared").log({"rank": "seed"}, timestamp=1.0)
    children = []
    try:
        for start in (0, 40):
            children.append(
                await asyncio.create_subprocess_exec(
                    sys.executable,
                    os.path.abspath(__file__),
                    "append",
                    str(path),
                    str(start),
                    stdin=asyncio.subprocess.PIPE,
                    stdout=asyncio.subprocess.PIPE,
                    env=dict(os.environ, PYTHONUNBUFFERED="1"),
                )
            )
        for child in children:
            assert await asyncio.wait_for(child.stdout.readline(), 10) == b"ready\n"
        for child in children:
            child.stdin.write(b"run\n")
            await child.stdin.drain()
        for child in children:
            assert await asyncio.wait_for(child.wait(), 30) == 0
    finally:
        for child in children:
            if child.returncode is None:
                child.kill()
                await child.wait()
    async with AsyncBeaverDB(path) as db:
        log = db.log("shared")
        entries = await log.range()
        assert entries[0].data["rank"] == "seed"
        ranks = sorted(entry.data["rank"] for entry in entries[1:])
        assert ranks == list(range(80))
        assert len({entry.timestamp for entry in entries}) == 81
    with closing(sqlite3.connect(path)) as sql:
        assert sql.execute("PRAGMA integrity_check").fetchone() == ("ok",)


async def worker(mode, path, start):
    async with AsyncBeaverDB(path, connection_timeout=30) as db:
        if mode == "lock":
            async with db.transaction():
                log = db.log("shared", indexed=["rank"])
                await log.clear()
                await log.log({"rank": 99}, timestamp=1.0)
                print("locked", flush=True)
                await asyncio.to_thread(sys.stdin.readline)
            return
        log = db.log("shared")
        print("ready", flush=True)
        assert await asyncio.to_thread(sys.stdin.readline) == "run\n"
        for rank in range(start, start + 40):
            await log.log({"rank": rank}, timestamp=10.0)


if __name__ == "__main__":
    asyncio.run(
        worker(sys.argv[1], sys.argv[2], int(sys.argv[3]) if len(sys.argv) > 3 else 0)
    )
