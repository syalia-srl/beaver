#!/usr/bin/env python3
"""The automatic mutation-event oracle, run against installed 2.5 or the 3.0 wheel.

Every case opens a fresh file, opens the manager's event bus (except the
explicit no-bus case), performs one public operation or a short sequence, and
records the rows on the manager's ``__events_<topic>__`` channel in publish
order. The envelope id and wall clock are checked for shape but not compared,
because 2.5 and 3.0 each mint their own.

Usage::

    $PY25 plans/contract/probe_auto_events.py --impl 25 --json /tmp/auto25.json
    $PY30 plans/contract/probe_auto_events.py --impl 30 --json /tmp/auto30.json

The differential test in ``spike/dict/tests/test_auto_events_differential.py``
runs both and compares every case, naming the recorded deviations instead of
hiding them.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import io
import json
import re
import sqlite3
import sys
import tempfile
import traceback
from pathlib import Path

ID_HEX = re.compile(r"^[0-9a-f]{32}$")


def load(impl: str):
    import beaver
    from importlib.metadata import version
    import pathlib

    location = pathlib.Path(beaver.__file__).resolve()
    installed = version("beaver-db")
    if impl == "25":
        assert installed == "2.5.0", installed
    elif impl == "30":
        assert installed != "2.5.0", installed
    else:
        raise SystemExit(f"unknown impl {impl!r}")
    assert "site-packages" in location.parts, location
    assert "spike/dict/python" not in str(location), location
    return beaver


def events(path):
    """The event rows in publish order, with only observable fields."""
    connection = sqlite3.connect(path)
    try:
        rows = connection.execute(
            "SELECT channel_name, message_payload FROM __beaver_pubsub_log__"
            " WHERE channel_name LIKE '__events_%' ORDER BY timestamp"
        ).fetchall()
    finally:
        connection.close()
    out = []
    for channel, payload in rows:
        envelope = json.loads(payload)
        out.append(
            {
                "channel": channel,
                "event": envelope["event"],
                "payload": envelope["payload"],
                "id_hex": bool(ID_HEX.match(envelope.get("id", ""))),
                "timestamp_float": isinstance(envelope.get("timestamp"), float),
            }
        )
    return out


async def open_db(mod, path):
    return await mod.AsyncBeaverDB(path).connect()


CASES = {}
FAILED = {}


def case(name, failed=False):
    def register(fn):
        CASES[name] = fn
        FAILED[name] = failed
        return fn

    return register


def bus(manager):
    """Both 2.5 and 3.0 create and cache the bus on property access."""
    return manager.events


@case("dict.set")
async def _(db, impl):
    m = db.dict("d")
    bus(m)
    await m.set("a", 1)


@case("dict.set.idempotent")
async def _(db, impl):
    m = db.dict("d")
    bus(m)
    await m.set("a", 1)
    await m.set("a", 1)


@case("dict.delete")
async def _(db, impl):
    m = db.dict("d")
    bus(m)
    await m.set("a", 1)
    await m.delete("a")


@case("dict.delete.missing", failed=True)
async def _(db, impl):
    m = db.dict("d")
    bus(m)
    await m.delete("missing")


@case("dict.clear.empty")
async def _(db, impl):
    m = db.dict("d")
    bus(m)
    await m.clear()


@case("dict.clear")
async def _(db, impl):
    m = db.dict("d")
    bus(m)
    await m.set("a", 1)
    await m.clear()


@case("dict.pop")
async def _(db, impl):
    m = db.dict("d")
    bus(m)
    await m.set("a", 1)
    await m.pop("a")


@case("dict.pop.missing")
async def _(db, impl):
    m = db.dict("d")
    bus(m)
    await m.pop("a")


@case("list.push")
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.push("a")


@case("list.prepend")
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.prepend("a")


@case("list.insert.middle")
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.push("a")
    await m.push("c")
    await m.insert(1, "b")


@case("list.insert.head")
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.push("a")
    await m.insert(0, "b")


@case("list.insert.tail")
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.push("a")
    await m.insert(1, "b")


@case("list.insert.negative")
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.push("a")
    await m.insert(-3, "b")


@case("list.insert.empty")
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.insert(0, "a")


@case("list.set")
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.push("a")
    await m.set(0, "b")


@case("list.set.out_of_range", failed=True)
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.push("a")
    await m.set(4, "b")


@case("list.delete")
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.push("a")
    await m.delete(0)


@case("list.delete.out_of_range", failed=True)
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.delete(0)


@case("list.pop.empty")
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.pop()


@case("list.pop")
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.push("a")
    await m.pop()


@case("list.deque.empty")
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.deque()


@case("list.deque")
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.push("a")
    await m.deque()


@case("list.clear")
async def _(db, impl):
    m = db.list("l")
    bus(m)
    await m.clear()


@case("queue.put")
async def _(db, impl):
    m = db.queue("q")
    bus(m)
    await m.put({"x": 1}, 1)


@case("queue.get")
async def _(db, impl):
    m = db.queue("q")
    bus(m)
    await m.put({"x": 1}, 1)
    await m.get(block=False)


@case("queue.get.empty", failed=True)
async def _(db, impl):
    m = db.queue("q")
    bus(m)
    await m.get(block=False)


@case("queue.clear")
async def _(db, impl):
    m = db.queue("q")
    bus(m)
    await m.put({"x": 1}, 1)
    await m.clear()


@case("log.log")
async def _(db, impl):
    m = db.log("l")
    bus(m)
    await m.log({"x": 1})


@case("log.log.idempotent")
async def _(db, impl):
    m = db.log("l")
    bus(m)
    await m.log({"x": 1})
    await m.log({"x": 1})


@case("log.clear")
async def _(db, impl):
    m = db.log("l")
    bus(m)
    await m.log({"x": 1})
    await m.clear()


@case("blob.put")
async def _(db, impl):
    m = db.blob("b")
    bus(m)
    await m.put("k", b"one")


@case("blob.set")
async def _(db, impl):
    m = db.blob("b")
    bus(m)
    await m.set("k", b"one")


@case("blob.delete")
async def _(db, impl):
    m = db.blob("b")
    bus(m)
    await m.put("k", b"one")
    await m.delete("k")


@case("blob.delete.missing", failed=True)
async def _(db, impl):
    m = db.blob("b")
    bus(m)
    await m.delete("missing")


@case("blob.clear")
async def _(db, impl):
    m = db.blob("b")
    bus(m)
    await m.clear()


@case("docs.index")
async def _(db, impl):
    m = db.docs("d")
    bus(m)
    await m.index(id="x", body={"text": "hello"})


@case("docs.index.update")
async def _(db, impl):
    m = db.docs("d")
    bus(m)
    await m.index(id="x", body={"text": "hello"})
    await m.index(id="x", body={"text": "hello"})


@case("docs.drop")
async def _(db, impl):
    m = db.docs("d")
    bus(m)
    await m.index(id="x", body={"text": "hello"})
    await m.drop("x")


@case("docs.drop.missing")
async def _(db, impl):
    m = db.docs("d")
    bus(m)
    await m.drop("missing")


@case("docs.drop.document")
async def _(db, impl):
    m = db.docs("d")
    bus(m)
    doc = await m.index(id="x", body={"text": "hello"})
    await m.drop(doc)


@case("vectors.set")
async def _(db, impl):
    m = db.vectors("v")
    bus(m)
    await m.set("a", [1.0, 0.0])


@case("vectors.set.idempotent")
async def _(db, impl):
    m = db.vectors("v")
    bus(m)
    await m.set("a", [1.0, 0.0])
    await m.set("a", [1.0, 0.0])


@case("vectors.delete")
async def _(db, impl):
    m = db.vectors("v")
    bus(m)
    await m.set("a", [1.0, 0.0])
    await m.delete("a")


@case("vectors.delete.missing")
async def _(db, impl):
    m = db.vectors("v")
    bus(m)
    await m.delete("missing")


@case("graph.link")
async def _(db, impl):
    m = db.graph("g")
    bus(m)
    await m.link("a", "b", "l")


@case("graph.link.idempotent")
async def _(db, impl):
    m = db.graph("g")
    bus(m)
    await m.link("a", "b", "l")
    await m.link("a", "b", "l")


@case("graph.unlink")
async def _(db, impl):
    m = db.graph("g")
    bus(m)
    await m.link("a", "b", "l")
    await m.unlink("a", "b", "l")


@case("graph.unlink.missing")
async def _(db, impl):
    m = db.graph("g")
    bus(m)
    await m.unlink("a", "b", "l")


@case("channel.publish")
async def _(db, impl):
    m = db.channel("c")
    bus(m)
    await m.publish({"x": 1})


@case("channel.clear")
async def _(db, impl):
    m = db.channel("c")
    bus(m)
    await m.publish({"x": 1})
    await m.clear()


@case("batch.dict")
async def _(db, impl):
    m = db.dict("d")
    bus(m)
    async with m.batched() as batch:
        batch.set("a", 1)
        batch.set("b", 2)


@case("batch.list")
async def _(db, impl):
    m = db.list("l")
    bus(m)
    async with m.batched() as batch:
        batch.push("a")
        batch.push("b")


@case("batch.blob")
async def _(db, impl):
    m = db.blob("b")
    bus(m)
    async with m.batched() as batch:
        batch.put("a", b"one")
        batch.put("b", b"two")


@case("batch.log")
async def _(db, impl):
    m = db.log("l")
    bus(m)
    async with m.batched() as batch:
        batch.log({"x": 1})
        batch.log({"x": 2})


@case("batch.docs")
async def _(db, impl):
    m = db.docs("d")
    bus(m)
    async with m.batched() as batch:
        batch.index(id="a", body={"text": "one"})
        batch.index(id="b", body={"text": "two"})


LOAD_DUMPS = {
    "dict": {
        "metadata": {"type": "Dict", "name": "x", "count": 2},
        "items": [{"key": "a", "value": 1}, {"key": "b", "value": 2}],
    },
    "list": {
        "metadata": {"type": "List", "name": "x", "count": 2},
        "items": ["a", "b"],
    },
    "queue": {
        "metadata": {"type": "Queue", "name": "x", "count": 2},
        "items": [
            {"priority": 1.0, "timestamp": 10.0, "data": {"a": 1}},
            {"priority": 2.0, "timestamp": 11.0, "data": {"b": 2}},
        ],
    },
    "log": {
        "metadata": {"type": "Log", "name": "x", "count": 2},
        "items": [
            {"timestamp": 10.0, "data": {"a": 1}},
            {"timestamp": 11.0, "data": {"b": 2}},
        ],
    },
    "blob": {
        "metadata": {"type": "BlobStore", "name": "x", "count": 2},
        "items": [
            {
                "key": "a",
                "metadata": None,
                "size": 1,
                "payload": base64.b64encode(b"1").decode(),
            },
            {
                "key": "b",
                "metadata": None,
                "size": 1,
                "payload": base64.b64encode(b"2").decode(),
            },
        ],
    },
    "docs": {
        "metadata": {"type": "Documents", "name": "x", "count": 2},
        "items": [
            {"id": "a", "body": {"text": "one"}},
            {"id": "b", "body": {"text": "two"}},
        ],
    },
}


def load_case(kind, strategy):
    async def run(db, impl):
        manager = getattr(db, kind)("x")
        bus(manager)
        await manager.load(io.StringIO(json.dumps(LOAD_DUMPS[kind])), strategy=strategy)

    return run


for _kind in ("dict", "list", "queue", "log", "blob", "docs"):
    for _strategy in ("overwrite", "append"):
        CASE = f"load.{_kind}.{_strategy}"
        CASES[CASE] = load_case(_kind, _strategy)
        FAILED[CASE] = False


@case("transaction.commit")
async def _(db, impl):
    m = db.dict("d")
    bus(m)
    async with db.transaction():
        await m.set("a", 1)


@case("transaction.rollback", failed=True)
async def _(db, impl):
    m = db.dict("d")
    bus(m)
    async with db.transaction():
        await m.set("a", 1)
        raise RuntimeError("rollback")


@case("no-bus")
async def _(db, impl):
    m = db.dict("d")
    await m.set("a", 1)


@case("bus-created-no-listener")
async def _(db, impl):
    m = db.dict("d")
    bus(m)
    await m.set("a", 1)


async def run_case(mod, name, fn):
    tmp = tempfile.mkdtemp(prefix=f"oracle-{name}-")
    path = str(Path(tmp) / "x.db")
    db = await open_db(mod, path)
    error = None
    try:
        await fn(db, "25" if mod.__name__ == "beaver" else "30")
    except Exception as failure:  # noqa: BLE001
        error = type(failure).__name__
    finally:
        await db.close()
    return {
        "name": name,
        "failed": FAILED[name],
        "error": error,
        "events": events(path),
    }


async def main(impl, only):
    mod = load(impl)
    out = []
    names = [name for name in CASES if not only or name in only]
    for name in names:
        try:
            out.append(await run_case(mod, name, CASES[name]))
        except Exception as error:  # noqa: BLE001
            out.append(
                {
                    "name": name,
                    "failed": FAILED[name],
                    "error": f"harness: {type(error).__name__}: {error}",
                    "events": [],
                    "trace": traceback.format_exc(),
                }
            )
    return {"impl": impl, "cases": out}


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--impl", choices=("25", "30"), default="25")
    parser.add_argument("--only", nargs="*")
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    document = asyncio.run(main(args.impl, set(args.only or [])))
    text = json.dumps(document, indent=2, sort_keys=True)
    if args.json:
        args.json.write_text(text + "\n", encoding="utf-8")
        print(f"{len(document['cases'])} cases -> {args.json}")
    else:
        print(text)
