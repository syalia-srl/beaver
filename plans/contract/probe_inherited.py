"""Exercise the inherited, batch-scope and magic-method surface of beaver 2.5.

The manager probe (``probe_25.py``) covers the 103 direct manager operations.
This probe covers the rows the first manifest could not see: the nine operations
inherited from ``AsyncBeaverBase``, the six concrete batch scopes returned by
``batched()``, and the context-manager / iterator / query idioms callers use.

Run it with the 2.5 interpreter:

    $PY25 plans/contract/probe_inherited.py \
        --json plans/contract/evidence/probe_inherited.json
"""

from __future__ import annotations

import argparse
import asyncio
import json
import platform
import sqlite3
import sys
import tempfile
import traceback
from pathlib import Path

from beaver import AsyncBeaverDB, BeaverDB
from beaver.sketches import ApproximateSet

BASE_OPS = [
    "locked",
    "connection",
    "cache",
    "events",
    "acquire",
    "release",
    "renew",
    "on",
    "off",
]
MANAGERS = [
    "dict",
    "list",
    "queue",
    "log",
    "blob",
    "docs",
    "vectors",
    "sketch",
    "graph",
    "channel",
    "events",
]


class Report:
    def __init__(self) -> None:
        self.checks: dict[str, dict] = {}

    def record(
        self, test_id: str, ok: bool, observed, error: str | None = None
    ) -> None:
        self.checks[test_id] = {"ok": bool(ok), "observed": observed}
        if error:
            self.checks[test_id]["error"] = error

    def run(self, test_id: str, fn):
        try:
            observed = fn()
            self.record(test_id, True, observed)
            return observed
        except Exception as exc:  # noqa: BLE001 - the probe records failures
            self.record(test_id, False, None, f"{type(exc).__name__}: {exc}")
            return None

    async def arun(self, test_id: str, fn):
        try:
            observed = await fn()
            self.record(test_id, True, observed)
            return observed
        except Exception as exc:  # noqa: BLE001 - the probe records failures
            self.record(test_id, False, None, f"{type(exc).__name__}: {exc}")
            traceback.print_exc()
            return None

    @property
    def ok(self) -> bool:
        return all(item["ok"] for item in self.checks.values())


async def base_checks(db: AsyncBeaverDB, report: Report) -> None:
    d = db.dict("base")
    await d.set("k", "v")

    report.run("T25-BASE-LOCKED", lambda: (d.locked, isinstance(d.locked, bool)))
    report.run(
        "T25-BASE-CONNECTION",
        lambda: (d.connection is db.connection, type(d.connection).__name__),
    )
    report.run("T25-BASE-CACHE", lambda: type(d.cache).__name__)
    report.run("T25-BASE-EVENTS", lambda: type(d.events).__name__)

    async def acquire():
        acquired = await d.acquire()
        return {"acquired": acquired, "locked": d.locked}

    await report.arun("T25-BASE-ACQUIRE", acquire)

    async def renew():
        renewed = await d.renew()
        return {"renewed": renewed, "locked": d.locked}

    await report.arun("T25-BASE-RENEW", renew)

    async def release():
        await d.release()
        return {"locked": d.locked}

    await report.arun("T25-BASE-RELEASE", release)

    async def subscribe():
        async def callback(event):
            pass

        handler = await d.on("set", callback)
        return {"handler": type(handler).__name__}

    await report.arun("T25-BASE-ON", subscribe)

    async def unsubscribe():
        async def callback(event):
            pass

        await d.on("set", callback)
        await d.off("set", callback)
        return {"detached": True}

    await report.arun("T25-BASE-OFF", unsubscribe)

    # The nine operations are inherited by every data manager except the lock,
    # which implements its own four operations and does not subclass the base.
    missing = {}
    for manager in MANAGERS:
        handle = getattr(db, manager)(f"inherit-{manager}")
        absent = [name for name in BASE_OPS if not hasattr(handle, name)]
        if absent:
            missing[manager] = absent
    report.record("T25-BASE-INHERITED", not missing, {"missing": missing})


async def batch_checks(db: AsyncBeaverDB, report: Report) -> None:
    async def dict_batch():
        async with db.dict("batch-dict").batched() as batch:
            batch["a"] = 1
            batch.set("b", 2)
            name = type(batch).__name__
        report.record(
            "T25-MAGIC-ASYNC-DICT-BATCH-AENTER", name == "AsyncDictBatch", name
        )
        return {"class": name, "count": await db.dict("batch-dict").count()}

    await report.arun("T25-BATCH-ASYNC-DICT-BATCH", dict_batch)

    async def list_batch():
        manager = db.list("batch-list")
        # Seed one item so the batch has both a minimum and a maximum order key;
        # the 2.5 batch mints the same key when push and prepend start empty.
        await manager.push("seed")
        async with manager.batched() as batch:
            batch.push(1)
            batch.prepend(0)
            name = type(batch).__name__
        report.record(
            "T25-MAGIC-ASYNC-LIST-BATCH-AENTER", name == "AsyncListBatch", name
        )
        return {"class": name, "count": await manager.count()}

    await report.arun("T25-BATCH-ASYNC-LIST-BATCH", list_batch)

    async def log_batch():
        async with db.log("batch-log").batched() as batch:
            batch.log({"n": 1})
            batch.log({"n": 2})
            name = type(batch).__name__
        report.record("T25-MAGIC-ASYNC-LOG-BATCH-AENTER", name == "AsyncLogBatch", name)
        return {"class": name, "count": await db.log("batch-log").count()}

    await report.arun("T25-BATCH-ASYNC-LOG-BATCH", log_batch)

    async def blob_batch():
        async with db.blob("batch-blob").batched() as batch:
            batch.put("k", b"value")
            name = type(batch).__name__
        report.record(
            "T25-MAGIC-ASYNC-BLOB-BATCH-AENTER", name == "AsyncBlobBatch", name
        )
        return {"class": name, "count": await db.blob("batch-blob").count()}

    await report.arun("T25-BATCH-ASYNC-BLOB-BATCH", blob_batch)

    async def docs_batch():
        async with db.docs("batch-docs").batched() as batch:
            batch.index(id="d1", body={"text": "hello"})
            name = type(batch).__name__
        report.record(
            "T25-MAGIC-ASYNC-DOCUMENTS-BATCH-AENTER",
            name == "AsyncDocumentsBatch",
            name,
        )
        return {"class": name, "count": await db.docs("batch-docs").count()}

    await report.arun("T25-BATCH-ASYNC-DOCUMENTS-BATCH", docs_batch)

    async def sketch_batch():
        async with db.sketch("batch-sketch").batched() as batch:
            batch.add("x")
            name = type(batch).__name__
        report.record(
            "T25-MAGIC-ASYNC-SKETCH-BATCH-AENTER", name == "AsyncSketchBatch", name
        )
        return {"class": name, "count": await db.sketch("batch-sketch").count()}

    await report.arun("T25-BATCH-ASYNC-SKETCH-BATCH", sketch_batch)


async def magic_checks(db: AsyncBeaverDB, report: Report, path: Path) -> None:
    async def manager_context():
        manager = db.dict("magic-dict")
        async with manager:
            inside = manager.locked
        return {"locked_inside": inside, "locked_after": manager.locked}

    await report.arun("T25-MAGIC-ASYNC-BEAVER-BASE-AENTER", manager_context)

    async def db_context():
        second = AsyncBeaverDB(str(path) + ".ctx")
        async with second as handle:
            connected = handle.connection is not None
        return {"connected": connected}

    await report.arun("T25-MAGIC-ASYNC-BEAVER-DB-AENTER", db_context)

    async def sync_context():
        with BeaverDB(str(path) + ".sync") as sync_db:
            sync_db.dict("x").set("k", "v")
            value = sync_db.dict("x").get("k")
        return {"value": value}

    await report.arun("T25-MAGIC-BEAVER-DB-ENTER", sync_context)

    async def transaction_context():
        d = db.dict("magic-tx")
        async with db.transaction():
            await d.set("committed", 1)

        async def rollback():
            async with db.transaction():
                await d.set("rolled-back", 1)
                raise RuntimeError("rollback")

        try:
            await rollback()
        except RuntimeError:
            pass
        return {
            "committed": await d.fetch("committed", None),
            "rolled_back": await d.fetch("rolled-back", None),
        }

    await report.arun("T25-MAGIC-TRANSACTION-AENTER", transaction_context)

    async def dict_iterator():
        manager = db.dict("magic-iter-dict")
        await manager.set("k", "v")
        return [key async for key in manager]

    await report.arun("T25-MAGIC-ASYNC-BEAVER-DICT-AITER", dict_iterator)

    async def list_iterator():
        manager = db.list("magic-iter-list")
        await manager.push("a")
        return [value async for value in manager]

    await report.arun("T25-MAGIC-ASYNC-BEAVER-LIST-AITER", list_iterator)

    async def queue_iterator():
        manager = db.queue("magic-iter-queue")
        await manager.put("q", 0)
        return [item.data async for item in manager]

    await report.arun("T25-MAGIC-ASYNC-BEAVER-QUEUE-AITER", queue_iterator)

    async def blob_iterator():
        manager = db.blob("magic-iter-blob")
        await manager.put("k", b"v")
        return [key async for key in manager]

    await report.arun("T25-MAGIC-ASYNC-BEAVER-BLOB-AITER", blob_iterator)

    async def docs_iterator():
        manager = db.docs("magic-iter-docs")
        await manager.index(id="d1", body={"text": "hello"})
        return [doc.id async for doc in manager]

    await report.arun("T25-MAGIC-ASYNC-BEAVER-DOCUMENTS-AITER", docs_iterator)

    async def vectors_iterator():
        manager = db.vectors("magic-iter-vectors")
        await manager.set("v1", [0.1, 0.2, 0.3])
        return [item.id async for item in manager]

    await report.arun("T25-MAGIC-ASYNC-BEAVER-VECTORS-AITER", vectors_iterator)

    def sketch_value():
        sketch = ApproximateSet(capacity=1000)
        sketch.add(b"x")
        return {"len": len(sketch), "contains": b"x" in sketch}

    report.run("T25-MAGIC-APPROXIMATE-SET-CONTAINS", sketch_value)

    async def document_query():
        docs = db.docs("magic-query")
        await docs.index(id="d1", body={"text": "hello world"})
        query = docs.query().fts("hello")
        awaited = await query
        iterated = [result.document.id async for result in query]
        return {
            "awaited": [result.document.id for result in awaited],
            "iterated": iterated,
        }

    await report.arun("T25-MAGIC-DOCUMENT-QUERY-AWAIT", document_query)


async def main(json_path: Path | None) -> int:
    work = Path(tempfile.mkdtemp(prefix="beaver-inherited-"))
    path = work / "probe.db"
    report = Report()
    db = await AsyncBeaverDB(str(path)).connect()
    try:
        await base_checks(db, report)
        await batch_checks(db, report)
        await magic_checks(db, report, path)
    finally:
        await db.close()

    payload = {
        "versions": {
            "python": platform.python_version(),
            "sqlite": sqlite3.sqlite_version,
            "beaver": __import__("beaver").__version__,
        },
        "checks": report.checks,
        "ok": report.ok,
        "count": len(report.checks),
        "passed": sum(1 for item in report.checks.values() if item["ok"]),
    }
    text = json.dumps(payload, indent=2, sort_keys=True)
    if json_path:
        json_path.parent.mkdir(parents=True, exist_ok=True)
        json_path.write_text(text + "\n")
    print(text)
    return 0 if report.ok else 1


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    sys.exit(asyncio.run(main(args.json)))
