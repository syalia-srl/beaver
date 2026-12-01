"""Exercise every public 2.5 manager operation on a synthetic database."""

import argparse, asyncio, json, os, sys, tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
from beaver import AsyncBeaverDB

RESULTS = {}


def op(mid):
    def deco(fn):
        async def run(db):
            try:
                await fn(db)
                RESULTS[mid] = ("E", "ok")
            except Exception as e:
                RESULTS[mid] = ("F", f"{type(e).__name__}: {e}")

        run.__name__ = mid
        CASES.append((mid, run))
        return run

    return deco


CASES = []


@op("dict.is_system")
async def _(db):
    assert db.dict("__metadata__").is_system() is True
    assert db.dict("ana").is_system() is False


@op("dict.set")
async def _(db):
    await db.dict("d").set("k", {"x": 1})


@op("dict.get")
async def _(db):
    assert await db.dict("d").get("k") == {"x": 1}


@op("dict.delete")
async def _(db):
    await db.dict("d").set("del", 1)
    await db.dict("d").delete("del")
    assert not await db.dict("d").contains("del")


@op("dict.fetch")
async def _(db):
    assert await db.dict("d").fetch("missing", 7) == 7


@op("dict.pop")
async def _(db):
    await db.dict("d").set("pop", 3)
    assert await db.dict("d").pop("pop") == 3


@op("dict.count")
async def _(db):
    assert await db.dict("d").count() >= 1


@op("dict.contains")
async def _(db):
    assert await db.dict("d").contains("k")


@op("dict.clear")
async def _(db):
    await db.dict("clear").set("a", 1)
    await db.dict("clear").clear()
    assert await db.dict("clear").count() == 0


@op("dict.keys")
async def _(db):
    assert "k" in [k async for k in db.dict("d").keys()]


@op("dict.values")
async def _(db):
    assert {"x": 1} in [v async for v in db.dict("d").values()]


@op("dict.items")
async def _(db):
    assert ("k", {"x": 1}) in [i async for i in db.dict("d").items()]


@op("dict.dump")
async def _(db):
    rows = await db.dict("d").dump()
    assert isinstance(rows, dict) and rows.get("items")


@op("dict.load")
async def _(db):
    import io

    payload = {
        "metadata": {"type": "Dict", "name": "load"},
        "items": [{"key": "a", "value": 1}],
    }
    await db.dict("load").load(io.StringIO(json.dumps(payload)))
    assert await db.dict("load").get("a") == 1


@op("dict.batched")
async def _(db):
    async with db.dict("batch").batched() as b:
        b.set("a", 1)
        b.set("b", 2)
    assert await db.dict("batch").count() == 2


@op("list.push")
async def _(db):
    await db.list("l").push("a")


@op("list.prepend")
async def _(db):
    await db.list("l").prepend("z")


@op("list.insert")
async def _(db):
    await db.list("l").insert(1, "m")


@op("list.get")
async def _(db):
    assert (await db.list("l").get(0)) is not None


@op("list.set")
async def _(db):
    await db.list("l").set(0, "A")


@op("list.delete")
async def _(db):
    await db.list("l").delete(0)


@op("list.count")
async def _(db):
    assert await db.list("l").count() >= 2


@op("list.contains")
async def _(db):
    assert await db.list("l").contains("m")


@op("list.pop")
async def _(db):
    assert await db.list("l").pop() is not None


@op("list.deque")
async def _(db):
    assert await db.list("l").deque() is not None


@op("list.clear")
async def _(db):
    await db.list("clear").push(1)
    await db.list("clear").clear()
    assert await db.list("clear").count() == 0


@op("list.dump")
async def _(db):
    assert isinstance(await db.list("l").dump(), dict)


@op("list.load")
async def _(db):
    import io

    await db.list("load").load(
        io.StringIO(
            json.dumps(
                {"metadata": {"type": "List", "name": "load"}, "items": ["a", "b"]}
            )
        )
    )
    assert await db.list("load").get(1) == "b"


@op("list.batched")
async def _(db):
    await db.list("batch").push(9)
    async with db.list("batch").batched() as b:
        b.push(1)
        b.prepend(0)
    assert await db.list("batch").count() == 3


@op("queue.put")
async def _(db):
    await db.queue("q").put({"n": 1}, 1.0)


@op("queue.peek")
async def _(db):
    assert (await db.queue("q").peek()) is not None


@op("queue.get")
async def _(db):
    assert (await db.queue("q").get(block=False)) is not None


@op("queue.count")
async def _(db):
    assert await db.queue("q").count() >= 0


@op("queue.clear")
async def _(db):
    await db.queue("clear").put(1, 1.0)
    await db.queue("clear").clear()
    assert await db.queue("clear").count() == 0


@op("queue.dump")
async def _(db):
    assert isinstance(await db.queue("q").dump(), dict)


@op("queue.load")
async def _(db):
    import io

    payload = {
        "metadata": {"type": "Queue", "name": "load"},
        "items": [{"priority": 1.0, "data": {"n": 2}}],
    }
    await db.queue("load").load(io.StringIO(json.dumps(payload)))
    assert await db.queue("load").count() == 1


@op("log.log")
async def _(db):
    await db.log("g").log({"n": 1})


@op("log.range")
async def _(db):
    assert len(await db.log("g").range()) >= 1


@op("log.indexes")
async def _(db):
    assert isinstance(await db.log("g", indexed=["n"]).indexes(), list)


@op("log.explain")
async def _(db):
    assert (await db.log("g").explain([])) is not None


@op("log.reindex")
async def _(db):
    assert isinstance(await db.log("g", indexed=["n"]).reindex(), int)


@op("log.live")
async def _(db):
    async def take():
        async for _ in db.log("g").live(poll_interval=0.02):
            return True

    task = asyncio.create_task(take())
    await asyncio.sleep(0.05)
    await db.log("g").log({"n": 2})
    assert await asyncio.wait_for(task, 2)


@op("log.count")
async def _(db):
    assert await db.log("g").count() >= 1


@op("log.clear")
async def _(db):
    await db.log("clear").log({"n": 1})
    await db.log("clear").clear()
    assert await db.log("clear").count() == 0


@op("log.dump")
async def _(db):
    assert isinstance(await db.log("g").dump(), dict)


@op("log.load")
async def _(db):
    import io

    payload = {
        "metadata": {"type": "Log", "name": "load"},
        "items": [{"timestamp": 1.0, "data": {"n": 1}}],
    }
    await db.log("load").load(io.StringIO(json.dumps(payload)))
    assert await db.log("load").count() == 1


@op("log.batched")
async def _(db):
    async with db.log("batch").batched() as b:
        b.log({"n": 1})
        b.log({"n": 2})
    assert await db.log("batch").count() == 2


@op("blob.put")
async def _(db):
    await db.blob("b").put("a", b"abc", {"kind": "x"})


@op("blob.fetch")
async def _(db):
    item = await db.blob("b").fetch("a")
    assert item.data == b"abc"


@op("blob.get")
async def _(db):
    assert await db.blob("b").get("a") == b"abc"


@op("blob.set")
async def _(db):
    await db.blob("b").set("a", b"abcd")


@op("blob.delete")
async def _(db):
    await db.blob("b").delete("a")
    assert not await db.blob("b").contains("a")


@op("blob.count")
async def _(db):
    assert await db.blob("b").count() >= 0


@op("blob.contains")
async def _(db):
    await db.blob("b").put("c", b"1")
    assert await db.blob("b").contains("c")


@op("blob.clear")
async def _(db):
    await db.blob("clear").put("a", b"1")
    await db.blob("clear").clear()
    assert await db.blob("clear").count() == 0


@op("blob.keys")
async def _(db):
    assert [k async for k in db.blob("b").keys()]


@op("blob.items")
async def _(db):
    assert [i async for i in db.blob("b").items()]


@op("blob.dump")
async def _(db):
    assert isinstance(await db.blob("b").dump(), dict)


@op("blob.load")
async def _(db):
    import base64, io

    payload = {
        "metadata": {"type": "Blob", "name": "load"},
        "items": [{"key": "a", "payload": base64.b64encode(b"abc").decode()}],
    }
    await db.blob("load").load(io.StringIO(json.dumps(payload)))
    assert await db.blob("load").get("a") == b"abc"


@op("blob.batched")
async def _(db):
    async with db.blob("batch").batched() as b:
        b.put("a", b"1")
        b.put("b", b"2")
    assert await db.blob("batch").count() == 2


@op("docs.index")
async def _(db):
    await db.docs("docs").index(body={"title": "alpha"}, id="1")


@op("docs.get")
async def _(db):
    assert (await db.docs("docs").get("1")).body["title"] == "alpha"


@op("docs.get_many")
async def _(db):
    assert len(await db.docs("docs").get_many(["1"])) == 1


@op("docs.drop")
async def _(db):
    await db.docs("docs").drop("1")


@op("docs.query")
async def _(db):
    await db.docs("docs").index(body={"title": "alpha"}, id="2")
    assert len(await db.docs("docs").query().fts("alpha").execute()) >= 1


@op("docs.search")
async def _(db):
    assert len(await db.docs("docs").search("alpha")) >= 1


@op("docs.count")
async def _(db):
    assert await db.docs("docs").count() >= 1


@op("docs.clear")
async def _(db):
    await db.docs("clear").index(body={"title": "x"}, id="1")
    await db.docs("clear").clear()
    assert await db.docs("clear").count() == 0


@op("docs.dump")
async def _(db):
    assert isinstance(await db.docs("docs").dump(), dict)


@op("docs.load")
async def _(db):
    import io

    payload = {
        "metadata": {"type": "Documents", "name": "load"},
        "items": [{"id": "1", "body": {"title": "alpha"}}],
    }
    await db.docs("load").load(io.StringIO(json.dumps(payload)))
    assert await db.docs("load").count() == 1


@op("docs.batched")
async def _(db):
    async with db.docs("batch").batched() as b:
        b.index({"title": "alpha"}, id="1")
        b.index({"title": "beta"}, id="2")
    assert await db.docs("batch").count() == 2


@op("vectors.set")
async def _(db):
    await db.vectors("v").set("a", [1.0, 0.0, 0.0])


@op("vectors.get")
async def _(db):
    item = await db.vectors("v").get("a")
    assert item.id == "a"


@op("vectors.delete")
async def _(db):
    await db.vectors("v").set("gone", [0.0, 1.0, 0.0])
    await db.vectors("v").delete("gone")


@op("vectors.near")
async def _(db):
    assert (await db.vectors("v").near([1.0, 0.0, 0.0], k=1))[0].id == "a"


@op("vectors.count")
async def _(db):
    assert await db.vectors("v").count() >= 1


@op("vectors.clear")
async def _(db):
    await db.vectors("clear").set("a", [1.0, 0.0])
    await db.vectors("clear").clear()
    assert await db.vectors("clear").count() == 0


@op("sketch.add")
async def _(db):
    await db.sketch("s").add("ana")


@op("sketch.contains")
async def _(db):
    assert await db.sketch("s").contains("ana")


@op("sketch.count")
async def _(db):
    assert await db.sketch("s").count() >= 1


@op("sketch.batched")
async def _(db):
    async with db.sketch("batch").batched() as b:
        b.add("ana")
        b.add("ben")
    assert await db.sketch("batch").count() == 2


@op("sketch.clear")
async def _(db):
    await db.sketch("clear").add("ana")
    await db.sketch("clear").clear()
    assert await db.sketch("clear").count() == 0


@op("graph.link")
async def _(db):
    await db.graph("g").link("a", "b", "knows", {"w": 1})


@op("graph.unlink")
async def _(db):
    await db.graph("g").unlink("a", "b", "knows")


@op("graph.linked")
async def _(db):
    await db.graph("g").link("a", "b", "knows")
    assert await db.graph("g").linked("a", "b", "knows")


@op("graph.get")
async def _(db):
    await db.graph("g").link("a", "b", "knows", {"w": 1})
    edge = await db.graph("g").get("a", "b", "knows")
    assert edge.source == "a"


@op("graph.children")
async def _(db):
    assert [x async for x in db.graph("g").children("a")] == ["b"]


@op("graph.parents")
async def _(db):
    assert [x async for x in db.graph("g").parents("b")] == ["a"]


@op("graph.edges")
async def _(db):
    assert [e async for e in db.graph("g").edges("a")]


@op("graph.count")
async def _(db):
    assert await db.graph("g").count() >= 1


@op("graph.clear")
async def _(db):
    await db.graph("clear").link("a", "b", "x")
    await db.graph("clear").clear()
    assert await db.graph("clear").count() == 0


@op("channel.publish")
async def _(db):
    await db.channel("c").publish({"n": 1})


@op("channel.listen")
async def _(db):
    async def take():
        async for msg in db.channel("c").listen():
            return msg

    task = asyncio.create_task(take())
    await asyncio.sleep(0.05)
    await db.channel("c").publish({"n": 2})
    assert await asyncio.wait_for(task, 2)


@op("channel.history")
async def _(db):
    assert len(await db.channel("c").history()) >= 1


@op("channel.clear")
async def _(db):
    await db.channel("clear").publish(1)
    await db.channel("clear").clear()
    assert await db.channel("clear").count() == 0


@op("channel.count")
async def _(db):
    assert await db.channel("c").count() >= 1


@op("lock.acquire")
async def _(db):
    assert await db.lock("l.acquire").acquire(timeout=1)


@op("lock.renew")
async def _(db):
    lock = db.lock("l.renew")
    await lock.acquire(timeout=1)
    assert await lock.renew()


@op("lock.release")
async def _(db):
    lock = db.lock("l.release")
    await lock.acquire(timeout=1)
    await lock.release()
    assert not lock._acquired


@op("lock.clear")
async def _(db):
    lock = db.lock("l.clear")
    await lock.acquire(timeout=1)
    assert await lock.clear() in (True, False)


@op("events.attach")
async def _(db):
    seen = []
    handler = await db.dict("observer").events.attach("set", lambda e: seen.append(e))
    assert handler is not None


@op("events.detach")
async def _(db):
    seen = []
    cb = lambda e: seen.append(e)
    await db.dict("observer").events.attach("set", cb)
    await db.dict("observer").events.detach("set", cb)


@op("events.emit")
async def _(db):
    seen = []
    await db.dict("observer").events.attach("custom", lambda e: seen.append(e))
    await db.dict("observer").events.emit("custom", {"n": 1})
    await asyncio.sleep(0.1)
    assert seen


async def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--json", type=Path, help="write the result JSON to this path")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        db = await AsyncBeaverDB(os.path.join(tmp, "probe.db")).connect()
        try:
            for mid, run in CASES:
                await run(db)
        finally:
            await db.close()
    ok = sum(1 for v in RESULTS.values() if v[0] == "E")
    payload = {
        "total": len(CASES),
        "ok": ok,
        "fail": len(CASES) - ok,
        "results": RESULTS,
    }
    text = json.dumps(payload, indent=1, sort_keys=True)
    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(text + "\n")
    print(f"{ok} / {len(CASES)} operations executed; {len(CASES)-ok} failed")
    if not args.json:
        print(text)
    return 0 if ok == len(CASES) else 1


sys.exit(asyncio.run(main()))
