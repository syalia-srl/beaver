"""Public queue adapter against the installed wheel."""

import asyncio
import io
import json
import math
import sqlite3
import sys
import threading

import pytest
from pydantic import BaseModel, ValidationError

from beaver_spike import (
    AsyncBeaverDB,
    QueueItem,
    SessionClosedError,
    TransactionTimeoutError,
)


class Record(BaseModel):
    id: str
    rank: int = 0


def test_factory_and_item_shape(tmp_path):
    with pytest.raises(TypeError, match="name"):
        AsyncBeaverDB(tmp_path / "shape.db").queue(1)
    with pytest.raises(ValueError, match="nonempty"):
        AsyncBeaverDB(tmp_path / "shape.db").queue("")
    db = AsyncBeaverDB(tmp_path / "shape.db")
    with pytest.raises(TypeError):
        db.queue("q", password="secret")
    with pytest.raises(TypeError):
        db.queue("q", secret="secret")
    item = QueueItem(1.5, 2.5, "data")
    assert item._fields == ("priority", "timestamp", "data")
    assert tuple(item) == (1.5, 2.5, "data")
    assert item.priority == 1.5 and item[2] == "data"


@pytest.mark.asyncio
async def test_priority_order_ties_timestamps_and_coercion():
    async with AsyncBeaverDB(":memory:") as db:
        queue = db.queue("jobs")
        await queue.put("mid", 10)
        await queue.put("high", 1)
        await queue.put("low", 20)
        await queue.put("tie-first", 1)
        await queue.put("tie-second", 1)
        await queue.put("fraction", -0.5)
        await queue.put("boolean", True)
        await queue.put("string", "2.25")
        assert await queue.count() == 8
        seen = []
        async for item in queue:
            seen.append((item.priority, item.data))
            assert math.isfinite(item.timestamp) and item.timestamp > 0
        assert seen == [
            (-0.5, "fraction"),
            (1.0, "high"),
            (1.0, "tie-first"),
            (1.0, "tie-second"),
            (1.0, "boolean"),
            (2.25, "string"),
            (10.0, "mid"),
            (20.0, "low"),
        ]
        assert await queue.count() == 8
        assert (await queue.peek()).data == "fraction"
        assert await queue.count() == 8


@pytest.mark.asyncio
async def test_get_peek_count_clear_and_empty_errors():
    async with AsyncBeaverDB(":memory:") as db:
        queue = db.queue("state")
        assert await queue.peek() is None
        with pytest.raises(IndexError):
            await queue.get(block=False)
        with pytest.raises(TimeoutError):
            await queue.get(timeout=0.02)
        await queue.put({"value": 1}, 1)
        first = await queue.peek()
        assert first.data == {"value": 1}
        assert await queue.count() == 1
        fetched = await queue.get(block=False)
        assert fetched == first
        assert await queue.count() == 0
        await queue.put("a", 1)
        await queue.put("b", 2)
        await queue.clear()
        assert await queue.count() == 0
        assert await queue.peek() is None


@pytest.mark.asyncio
async def test_timeout_conversion_and_nonblocking_ignores_timeout():
    async with AsyncBeaverDB(":memory:") as db:
        queue = db.queue("deadline")
        # A nonblocking get ignores every timeout, including nonfinite values.
        with pytest.raises(IndexError):
            await queue.get(block=False, timeout=float("nan"))
        with pytest.raises(IndexError):
            await queue.get(block=False, timeout=-5)
        with pytest.raises(ValueError, match="NaN"):
            await queue.get(timeout=float("nan"))
        with pytest.raises(TimeoutError):
            await queue.get(timeout=-float("inf"))
        with pytest.raises(TimeoutError):
            await queue.get(timeout=-1)
        await queue.put("ready", 1)
        assert (await queue.get(timeout=-1)).data == "ready"
        await queue.put("zero", 1)
        assert (await queue.get(timeout=0)).data == "zero"

        async def produce():
            await asyncio.sleep(0.1)
            await queue.put("infinite", 1)

        producer = asyncio.create_task(produce())
        assert (await queue.get(timeout=float("inf"))).data == "infinite"
        await producer


@pytest.mark.asyncio
async def test_native_raw_get_paths():
    async with AsyncBeaverDB(":memory:") as db:
        queue = db.queue("raw-native")
        handle = queue._handle()
        with pytest.raises(IndexError):
            await handle.get_raw(False, None)
        with pytest.raises(ValueError, match="NaN"):
            await handle.get_raw(True, float("nan"))
        with pytest.raises(IndexError):
            await handle.get_raw(False, float("nan"))
        await queue.put("plain", 1)
        priority, timestamp, raw = await handle.get_raw(False, None)
        assert (priority, raw) == (1.0, '"plain"')
        assert math.isfinite(timestamp) and timestamp > 0
        await queue.put("blocking", 0)
        priority, timestamp, raw = await handle.get_raw(True, 1)
        assert (priority, raw) == (0.0, '"blocking"')
        assert math.isfinite(timestamp)


@pytest.mark.asyncio
async def test_raw_get_delivers_infinite_sqlite_fields(tmp_path):
    path = tmp_path / "fields.db"
    async with AsyncBeaverDB(path) as db:
        await db.queue("fields").put("seed", 0)
    with sqlite3.connect(path) as sql:
        sql.execute("DELETE FROM __beaver_priority_queues__")
        sql.execute(
            "INSERT INTO __beaver_priority_queues__"
            " (queue_name, priority, timestamp, data)"
            " VALUES ('fields', -9e999, 1, '\"negative\"'),"
            " ('fields', 9e999, -9e999, '\"positive\"')"
        )
        sql.commit()
    async with AsyncBeaverDB(path) as db:
        queue = db.queue("fields")
        handle = queue._handle()
        priority, timestamp, raw = await handle.get_raw(False, None)
        assert (priority, raw) == (-math.inf, '"negative"')
        assert math.isfinite(timestamp) and timestamp == 1.0
        priority, timestamp, raw = await handle.get_raw(False, None)
        assert (priority, timestamp, raw) == (math.inf, -math.inf, '"positive"')
        assert await queue.count() == 0


@pytest.mark.asyncio
async def test_waiting_releases_gil_and_other_tasks_run():
    async with AsyncBeaverDB(":memory:") as db:
        queue = db.queue("wait")
        ticks = 0

        async def consume():
            return await queue.get(timeout=2)

        task = asyncio.create_task(consume())
        for _ in range(10):
            await asyncio.sleep(0.01)
            ticks += 1
        assert ticks == 10
        assert not task.done()
        await queue.put("arrived", 1)
        assert (await task).data == "arrived"


@pytest.mark.asyncio
async def test_cancel_blocked_get_and_blocked_lock_admission(tmp_path):
    async with AsyncBeaverDB(tmp_path / "shared.db") as db:
        queue = db.queue("cancel")
        task = asyncio.create_task(queue.get(timeout=10))
        await asyncio.sleep(0.05)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert await queue.count() == 0
        await queue.put("kept", 1)

    async with (
        AsyncBeaverDB(tmp_path / "shared.db") as first,
        AsyncBeaverDB(tmp_path / "shared.db") as second,
    ):
        await first.queue("cancel").put("kept", 1)
        async with first.transaction():
            blocked = asyncio.create_task(second.queue("cancel").get(timeout=10))
            await asyncio.sleep(0.05)
            blocked.cancel()
            with pytest.raises(asyncio.CancelledError):
                await blocked
        assert (await second.queue("cancel").get(timeout=1)).data == "kept"


@pytest.mark.asyncio
async def test_queue_timeout_is_distinct_from_lock_timeout(tmp_path):
    path = tmp_path / "locked.db"
    async with AsyncBeaverDB(path) as db:
        await db.queue("locked").put("value", 1)
        blocker = await asyncio.create_subprocess_exec(
            sys.executable,
            "-c",
            (
                "import sqlite3, sys\n"
                "with sqlite3.connect(sys.argv[1]) as connection:\n"
                "    connection.execute('BEGIN IMMEDIATE')\n"
                "    print('locked', flush=True)\n"
                "    sys.stdin.read()\n"
            ),
            str(path),
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
        )
        try:
            assert await asyncio.wait_for(blocker.stdout.readline(), 3) == b"locked\n"
            with pytest.raises(TimeoutError) as info:
                await db.queue("locked").get(timeout=0.05)
            assert type(info.value) is TimeoutError
            with pytest.raises(TimeoutError):
                await db.queue("locked").get(timeout=0)
            with pytest.raises(TransactionTimeoutError):
                async with db.transaction(timeout=0.02):
                    pytest.fail("entered despite the external writer")
        finally:
            blocker.stdin.close()
            assert await asyncio.wait_for(blocker.wait(), 3) == 0
        assert (await db.queue("locked").get(timeout=1)).data == "value"


@pytest.mark.asyncio
async def test_decode_before_delete_retains_python_exception():
    async with AsyncBeaverDB(":memory:") as db:
        plain = db.queue("plain")
        await plain._handle().put_raw("{", 1)
        with pytest.raises(json.JSONDecodeError):
            await plain.get(block=False)
        assert await plain.count() == 1
        await plain._handle().put_raw('"fixed"', 0)
        assert (await plain.peek()).data == "fixed"

        typed = db.queue("typed", Record)
        await typed._handle().put_raw('{"id": 7}', 1)
        with pytest.raises(ValidationError):
            await typed.get(block=False)
        assert await typed.count() == 1
        await typed._handle().put_raw('{"id": "ok", "rank": 2}', 0)
        item = await typed.get(block=False)
        assert item.data == Record(id="ok", rank=2)


@pytest.mark.asyncio
async def test_pydantic_model_roundtrip_and_dump():
    async with AsyncBeaverDB(":memory:") as db:
        queue = db.queue("models", Record)
        await queue.put(Record(id="instance", rank=3), 1)
        await queue.put({"id": "mapping"}, 2)
        assert (await queue.peek()).data == Record(id="instance", rank=3)
        document = await queue.dump()
        assert document["metadata"]["type"] == "Queue"
        assert document["metadata"]["name"] == "models"
        assert document["metadata"]["count"] == 2
        assert document["items"][0]["data"] == {"id": "instance", "rank": 3}
        output = io.StringIO()
        assert await queue.dump(output, "json", indent=4) is None
        assert '\n    "metadata":' in output.getvalue()
        target = db.queue("models-copy", Record)
        await target.load(io.StringIO(output.getvalue()), "json")
        assert [item.data async for item in target] == [
            Record(id="instance", rank=3),
            Record(id="mapping", rank=0),
        ]


@pytest.mark.asyncio
async def test_file_interchange_json_and_jsonl(tmp_path):
    async with AsyncBeaverDB(tmp_path / "exchange.db") as db:
        source = db.queue("source")
        await source.put("mid", 10)
        await source.put("high", 1)
        await source.put(["low"], 20)
        for format in ("json", "jsonl"):
            if format == "json":
                document = await source.dump()
                assert document["metadata"]["count"] == 3
                assert [item["data"] for item in document["items"]] == [
                    "high",
                    "mid",
                    ["low"],
                ]
            else:
                with pytest.raises(ValueError, match="requires fp"):
                    await source.dump(format="jsonl")

            path = tmp_path / f"queue.{format}"
            with path.open("w", encoding="utf-8") as output:
                assert await source.dump(output, format, indent=2) is None
            target = db.queue(f"target-{format}")
            await target.put("stale", 0)
            with path.open(encoding="utf-8") as input_file:
                await target.load(input_file, format, "overwrite")
            assert [(item.priority, item.data) async for item in target] == [
                (1.0, "high"),
                (10.0, "mid"),
                (20.0, ["low"]),
            ]
            with path.open(encoding="utf-8") as input_file:
                await target.load(input_file, format, "append")
            assert await target.count() == 6

        atomic = db.queue("atomic")
        await atomic.put("keep", 1)
        malformed = '{"priority":1,"data":"new"}\n{'
        with pytest.raises(ValueError):
            await atomic.load(io.StringIO(malformed), "jsonl", "overwrite")
        assert [item.data async for item in atomic] == ["keep"]

        imported = io.StringIO(
            json.dumps(
                {
                    "metadata": {"ignored": True},
                    "items": [
                        {"priority": "2.5", "data": "fresh", "timestamp": 1},
                        {"priority": 1, "data": None},
                    ],
                }
            )
        )
        await atomic.load(imported, "json", "overwrite")
        rows = [item async for item in atomic]
        assert [row.data for row in rows] == [None, "fresh"]
        assert all(row.timestamp > 1 for row in rows)


@pytest.mark.asyncio
async def test_load_rejects_bad_shapes_without_writing():
    async with AsyncBeaverDB(":memory:") as db:
        queue = db.queue("strict")
        await queue.put("keep", 1)
        for format, payload in (
            ("json", "[]"),
            ("json", '{"items":{}}'),
            ("json", '{"items":[[]]}'),
            ("json", '{"items":[{"data":1}]}'),
            ("jsonl", '{"priority":1}\n'),
        ):
            with pytest.raises(ValueError):
                await queue.load(io.StringIO(payload), format)
            assert [item.data async for item in queue] == ["keep"]
        with pytest.raises(ValueError, match="format"):
            await queue.load(io.StringIO(""), "csv")
        with pytest.raises(ValueError, match="strategy"):
            await queue.load(io.StringIO(""), "json", "merge")
        blank = io.StringIO("\n   \n")
        await queue.load(blank, "jsonl", "append")
        assert await queue.count() == 1


@pytest.mark.asyncio
async def test_canceled_load_does_not_publish(tmp_path):
    started = threading.Event()
    release = threading.Event()

    class Input:
        def __init__(self):
            self.first = True

        def __iter__(self):
            return self

        def __next__(self):
            if self.first:
                self.first = False
                return '{"priority":1,"data":"partial"}\n'
            started.set()
            if not release.wait(3):
                raise RuntimeError("test did not release the reader")
            raise StopIteration

    async with AsyncBeaverDB(tmp_path / "cancel.db") as db:
        queue = db.queue("cancel-load")
        await queue.put("original", 1)
        task = asyncio.create_task(queue.load(Input(), "jsonl"))
        try:
            assert await asyncio.to_thread(started.wait, 2)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
        finally:
            release.set()
        assert [item.data async for item in queue] == ["original"]


@pytest.mark.asyncio
async def test_extended_json_roundtrip_and_nan_priority():
    async with AsyncBeaverDB(":memory:") as db:
        queue = db.queue("extended")
        await queue.put(float("nan"), float("inf"))
        item = await queue.peek()
        assert math.isnan(item.data) and math.isinf(item.priority)
        output = io.StringIO()
        await queue.dump(output, "jsonl")
        assert '"priority": Infinity' in output.getvalue()
        assert '"data": NaN' in output.getvalue()
        copy = db.queue("extended-copy")
        await copy.load(io.StringIO(output.getvalue()), "jsonl")
        copied = await copy.peek()
        assert math.isnan(copied.data) and math.isinf(copied.priority)
        with pytest.raises(RuntimeError):
            await queue.put("bad", float("nan"))
        assert await queue.count() == 1


@pytest.mark.asyncio
async def test_nested_transactions_and_scopes(tmp_path):
    async with AsyncBeaverDB(tmp_path / "nested.db") as db:
        queue = db.queue("scoped")
        async with db.transaction():
            await queue.put("root", 2)
            with pytest.raises(RuntimeError):
                async with db.transaction():
                    await queue.put("nested", 1)
                    raise RuntimeError("nested body")
            # Closing a nested handle leaves its writes to the root.
            assert await queue.count() == 2
        assert [item.data async for item in queue] == ["nested", "root"]

        with pytest.raises(RuntimeError):
            async with db.transaction():
                await queue.put("temporary", 0)
                raise RuntimeError("rollback root")
        assert [item.data async for item in queue] == ["nested", "root"]

        async with db.transaction():
            empty = db.queue("empty-scoped")
            with pytest.raises(ValueError, match="unscoped"):
                await empty.get()
            with pytest.raises(TimeoutError):
                await empty.get(timeout=0.01)
            assert (await queue.get(block=False)).data == "nested"
            assert await queue.count() == 1


@pytest.mark.asyncio
async def test_iteration_snapshot_does_not_include_later_puts():
    async with AsyncBeaverDB(":memory:") as db:
        queue = db.queue("snapshot")
        await queue.put("first", 1)
        await queue.put("second", 2)
        iterator = queue.__aiter__()
        assert (await anext(iterator)).data == "first"
        await queue.put("third", 0)
        assert [item.data async for item in iterator] == ["second"]
        assert [item.data async for item in queue] == ["third", "first", "second"]


@pytest.mark.asyncio
async def test_dump_file_is_atomic_and_replaces(tmp_path):
    async with AsyncBeaverDB(tmp_path / "file.db") as db:
        queue = db.queue("file")
        await queue.put("value", 1)
        path = tmp_path / "queue.json"
        path.write_text("old", encoding="utf-8")
        await queue.dump_file(path)
        document = json.loads(path.read_text(encoding="utf-8"))
        assert document["items"][0]["data"] == "value"
        with pytest.raises(ValueError, match="format"):
            await queue.dump_file(path, "csv")
        with pytest.raises(FileNotFoundError):
            await queue.dump_file(tmp_path / "missing" / "queue.json")


@pytest.mark.asyncio
async def test_handle_after_close_reports_session_closed(tmp_path):
    db = AsyncBeaverDB(tmp_path / "closed.db")
    await db.connect()
    queue = db.queue("closed")
    await db.close()
    with pytest.raises(SessionClosedError):
        await queue.count()
