"""Exercise every public 3.0 Python manager operation on a synthetic database."""

import argparse, asyncio, json, os, sys, tempfile
from pathlib import Path

from beaver_spike import AsyncBeaverDB

RESULTS = {}
CASES = []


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


@op("dict.is_system")
async def _(db):
    assert db.dict("d").is_system() is False
    for name in ("__metadata__", "__security__", "__beaver_event_registry__"):
        assert db.dict(name).is_system() is True


@op("dict.set")
async def _(db):
    await db.dict("d").set("k", {"x": 1})


@op("dict.get")
async def _(db):
    assert await db.dict("d").get("k") == {"x": 1}


@op("dict.fetch")
async def _(db):
    assert await db.dict("d").fetch("missing", 7) == 7


@op("dict.pop")
async def _(db):
    await db.dict("d").set("pop", 3)
    assert await db.dict("d").pop("pop") == 3


@op("dict.delete")
async def _(db):
    await db.dict("d").set("del", 1)
    await db.dict("d").delete("del")
    assert not await db.dict("d").contains("del")


@op("dict.contains")
async def _(db):
    assert await db.dict("d").contains("k")


@op("dict.count")
async def _(db):
    assert await db.dict("d").count() >= 1


@op("dict.clear")
async def _(db):
    await db.dict("clear").set("a", 1)
    await db.dict("clear").clear()
    assert await db.dict("clear").count() == 0


@op("dict.keys")
async def _(db):
    assert "k" in [k async for k in db.dict("d").keys()]


@op("dict.items")
async def _(db):
    assert ("k", {"x": 1}) in [i async for i in db.dict("d").items()]


@op("dict.values")
async def _(db):
    assert {"x": 1} in [v async for v in db.dict("d").values()]


@op("dict.batched")
async def _(db):
    async with db.dict("batch").batched() as b:
        b.set("a", 1)
        b.set("b", 2)
    assert await db.dict("batch").count() == 2


@op("dict.dump")
async def _(db):
    d = await db.dict("d").dump()
    assert isinstance(d, dict) and d["items"]


@op("dict.load")
async def _(db):
    import io

    src = await db.dict("d").dump()
    await db.dict("load").load(io.StringIO(json.dumps(src)))
    assert await db.dict("load").get("k") == {"x": 1}


@op("list.count")
async def _(db):
    await db.list("l").push("a")
    assert await db.list("l").count() == 1


@op("list.get")
async def _(db):
    assert await db.list("l").get(0) == "a"


@op("list.set")
async def _(db):
    await db.list("l").set(0, "A")
    assert await db.list("l").get(0) == "A"


@op("list.delete")
async def _(db):
    await db.list("l").delete(0)
    assert await db.list("l").count() == 0


@op("list.push")
async def _(db):
    await db.list("l.push").push(1)


@op("list.prepend")
async def _(db):
    await db.list("l.pre").prepend(0)


@op("list.insert")
async def _(db):
    await db.list("l.ins").push(1)
    await db.list("l.ins").insert(0, 0)
    assert await db.list("l.ins").get(0) == 0


@op("list.contains")
async def _(db):
    await db.list("l.con").push(1)
    assert await db.list("l.con").contains(1)


@op("list.clear")
async def _(db):
    await db.list("l.clear").push(1)
    await db.list("l.clear").clear()
    assert await db.list("l.clear").count() == 0


@op("list.pop")
async def _(db):
    await db.list("l.pop").push(1)
    assert await db.list("l.pop").pop() == 1


@op("list.deque")
async def _(db):
    await db.list("l.deq").push(1)
    assert await db.list("l.deq").deque() == 1


@op("list.batched")
async def _(db):
    async with db.list("l.batch").batched() as b:
        b.push(1)
        b.prepend(0)
    assert await db.list("l.batch").count() == 2


@op("list.dump")
async def _(db):
    assert isinstance(await db.list("l").dump(), dict)


@op("list.dump_file")
async def _(db):
    with tempfile.TemporaryDirectory() as t:
        p = Path(t) / "l.json"
        await db.list("l").dump_file(p)
        assert p.exists()


@op("list.load")
async def _(db):
    import io

    await db.list("l.src").push("a")
    src = await db.list("l.src").dump()
    await db.list("l.load").load(io.StringIO(json.dumps(src)))
    assert await db.list("l.load").count() == 1


@op("queue.put")
async def _(db):
    await db.queue("q").put({"n": 1}, 1.0)


@op("queue.peek")
async def _(db):
    assert (await db.queue("q").peek()) is not None


@op("queue.get")
async def _(db):
    await db.queue("q.get").put({"n": 1}, 1.0)
    assert (await db.queue("q.get").get(block=False)) is not None


@op("queue.count")
async def _(db):
    assert await db.queue("q").count() >= 1


@op("queue.clear")
async def _(db):
    await db.queue("q.clear").put(1, 1.0)
    await db.queue("q.clear").clear()
    assert await db.queue("q.clear").count() == 0


@op("queue.dump")
async def _(db):
    assert isinstance(await db.queue("q").dump(), dict)


@op("queue.dump_file")
async def _(db):
    with tempfile.TemporaryDirectory() as t:
        p = Path(t) / "q.json"
        await db.queue("q").dump_file(p)
        assert p.exists()


@op("queue.load")
async def _(db):
    import io

    src = await db.queue("q").dump()
    await db.queue("q.load").load(io.StringIO(json.dumps(src)))
    assert await db.queue("q.load").count() >= 1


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
        async for _ in db.log("g").live(0.02):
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
    await db.log("g.clear").log({"n": 1})
    await db.log("g.clear").clear()
    assert await db.log("g.clear").count() == 0


@op("log.dump")
async def _(db):
    assert isinstance(await db.log("g").dump(), dict)


@op("log.load")
async def _(db):
    import io

    src = await db.log("g").dump()
    await db.log("g.load").load(io.StringIO(json.dumps(src)))
    assert await db.log("g.load").count() >= 1


@op("log.batched")
async def _(db):
    async with db.log("g.batch").batched() as b:
        b.log({"n": 1})
        b.log({"n": 2})
    assert await db.log("g.batch").count() == 2


@op("blob.put")
async def _(db):
    await db.blob("b").put("a", b"abc", {"kind": "x"})


@op("blob.fetch")
async def _(db):
    assert (await db.blob("b").fetch("a")).data == b"abc"


@op("blob.get")
async def _(db):
    assert await db.blob("b").get("a") == b"abc"


@op("blob.set")
async def _(db):
    await db.blob("b").set("a", b"abcd")


@op("blob.delete")
async def _(db):
    await db.blob("b").delete("a")


@op("blob.count")
async def _(db):
    assert await db.blob("b").count() >= 0


@op("blob.contains")
async def _(db):
    await db.blob("b").put("c", b"1")
    assert await db.blob("b").contains("c")


@op("blob.clear")
async def _(db):
    await db.blob("b.clear").put("a", b"1")
    await db.blob("b.clear").clear()
    assert await db.blob("b.clear").count() == 0


@op("blob.keys")
async def _(db):
    assert [k async for k in db.blob("b").keys()]


@op("blob.items")
async def _(db):
    assert [i async for i in db.blob("b").items()]


@op("blob.dump")
async def _(db):
    assert isinstance(await db.blob("b").dump(payload=True), dict)


@op("blob.load")
async def _(db):
    import io

    await db.blob("b.src").put("a", b"abcd")
    src = await db.blob("b.src").dump(payload=True)
    await db.blob("b.load").load(io.StringIO(json.dumps(src)))
    assert await db.blob("b.load").get("a") == b"abcd"


@op("blob.batched")
async def _(db):
    async with db.blob("b.batch").batched() as b:
        b.put("a", b"1")
        b.put("b", b"2")
    assert await db.blob("b.batch").count() == 2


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
    await db.docs("d.clear").index(body={"title": "x"}, id="1")
    await db.docs("d.clear").clear()
    assert await db.docs("d.clear").count() == 0


@op("docs.dump")
async def _(db):
    assert isinstance(await db.docs("docs").dump(), dict)


@op("docs.load")
async def _(db):
    import io

    src = await db.docs("docs").dump()
    await db.docs("d.load").load(io.StringIO(json.dumps(src)))
    assert await db.docs("d.load").count() >= 1


@op("docs.batched")
async def _(db):
    async with db.docs("d.batch").batched() as b:
        b.index({"title": "alpha"}, id="1")
        b.index({"title": "beta"}, id="2")
    assert await db.docs("d.batch").count() == 2


@op("vectors.name")
async def _(db):
    assert db.vectors("v", dim=3).name == "v"


@op("vectors.set")
async def _(db):
    await db.vectors("v", dim=3).set("a", [1.0, 0.0, 0.0])


@op("vectors.get")
async def _(db):
    item = await db.vectors("v", dim=3).get("a")
    assert (item.id, item.vector, item.metadata, item.score) == (
        "a",
        [1.0, 0.0, 0.0],
        None,
        0.0,
    )


@op("vectors.delete")
async def _(db):
    await db.vectors("v", dim=3).set("gone", [0.0, 1.0, 0.0])
    await db.vectors("v", dim=3).delete("gone")


@op("vectors.near")
async def _(db):
    hits, info = await db.vectors("v", dim=3).near([1.0, 0.0, 0.0], k=1)
    assert hits[0].id == "a" and isinstance(info, dict)


@op("vectors.count")
async def _(db):
    assert await db.vectors("v", dim=3).count() >= 1


@op("vectors.clear")
async def _(db):
    await db.vectors("v.clear", dim=2).set("a", [1.0, 0.0])
    await db.vectors("v.clear", dim=2).clear()
    assert await db.vectors("v.clear", dim=2).count() == 0


@op("vectors.calibrate")
async def _(db):
    try:
        assert isinstance(await db.vectors("v", dim=3).calibrate(), list)
    except ValueError as e:
        assert "exact budget" in str(e)


@op("vectors.create_index")
async def _(db):
    assert isinstance(await db.vectors("v", dim=3).create_index(), dict)


@op("vectors.rebuild")
async def _(db):
    assert isinstance(await db.vectors("v", dim=3).rebuild(), dict)


@op("vectors.config")
async def _(db):
    assert isinstance(await db.vectors("v", dim=3).config(), dict)


@op("vectors.stats")
async def _(db):
    assert isinstance(await db.vectors("v", dim=3).stats(), dict)


@op("sketch.name")
async def _(db):
    assert db.sketch("s").name == "s"


@op("sketch.add")
async def _(db):
    await db.sketch("s").add("ana")


@op("sketch.add_many")
async def _(db):
    await db.sketch("s").add_many(["ana", "ben"])


@op("sketch.batched")
async def _(db):
    async with db.sketch("s.batch").batched() as b:
        b.add("ana")
        b.add("ben")
    assert await db.sketch("s.batch").count() >= 2


@op("sketch.contains")
async def _(db):
    assert await db.sketch("s").contains("ana")


@op("sketch.contains_many")
async def _(db):
    assert await db.sketch("s").contains_many(["ana", "ben"])


@op("sketch.count")
async def _(db):
    assert await db.sketch("s").count() >= 1


@op("sketch.stats")
async def _(db):
    assert isinstance(await db.sketch("s").stats(), dict)


@op("sketch.merge")
async def _(db):
    a = db.sketch("s.merge.a")
    b = db.sketch("s.merge.b")
    await a.add("x")
    await b.add("y")
    await a.merge(b)


@op("sketch.flush")
async def _(db):
    s = db.sketch("s.flush")
    await s.add("x")
    await s.flush()


@op("sketch.clear")
async def _(db):
    await db.sketch("s.clear").add("x")
    await db.sketch("s.clear").clear()
    assert await db.sketch("s.clear").count() == 0


@op("sketch.to_bytes")
async def _(db):
    assert isinstance(await db.sketch("s").to_bytes(), bytes)


@op("graph.link")
async def _(db):
    await db.graph("g").link("a", "b", "knows", {"w": 1})


@op("graph.unlink")
async def _(db):
    await db.graph("g").link("a", "b", "knows")
    await db.graph("g").unlink("a", "b", "knows")
    assert not await db.graph("g").linked("a", "b", "knows")


@op("graph.linked")
async def _(db):
    await db.graph("g").link("a", "b", "knows")
    assert await db.graph("g").linked("a", "b", "knows")


@op("graph.get")
async def _(db):
    await db.graph("g").link("a", "b", "knows", {"w": 1})
    edge = await db.graph("g").get("a", "b", "knows")
    assert edge.metadata == {"w": 1}


@op("graph.children")
async def _(db):
    await db.graph("g").link("a", "b", "knows")
    assert [x async for x in db.graph("g").children("a")] == ["b"]


@op("graph.parents")
async def _(db):
    await db.graph("g").link("a", "b", "knows")
    assert [x async for x in db.graph("g").parents("b")] == ["a"]


@op("graph.edges")
async def _(db):
    await db.graph("g").link("a", "b", "knows")
    assert [e async for e in db.graph("g").edges("a")]


@op("graph.count")
async def _(db):
    await db.graph("g").link("a", "b", "knows")
    assert await db.graph("g").count() >= 1


@op("graph.clear")
async def _(db):
    await db.graph("clear").link("a", "b", "x")
    await db.graph("clear").clear()
    assert await db.graph("clear").count() == 0


@op("lock.acquire")
async def _(db):
    lock = db.lock("probe.lock")
    assert await lock.acquire(block=False) is True
    assert lock._acquired is True
    await lock.release()
    assert lock._acquired is False


@op("lock.release")
async def _(db):
    lock = db.lock("probe.release")
    await lock.acquire()
    await lock.release()
    assert lock._acquired is False


@op("lock.renew")
async def _(db):
    lock = db.lock("probe.renew", lock_ttl=1.0)
    await lock.acquire()
    assert await lock.renew(2.0) is True
    await lock.release()


@op("lock.clear")
async def _(db):
    lock = db.lock("probe.clear")
    await lock.acquire()
    admin = db.lock("probe.clear")
    assert await admin.clear() is True
    assert admin._acquired is False
    assert lock._acquired is True
    await lock.release()


@op("channel.publish")
async def _(db):
    await db.channel("probe.channel").publish({"n": 1})


@op("channel.history")
async def _(db):
    history = await db.channel("probe.channel").history()
    assert history[-1].payload == {"n": 1}


@op("channel.count")
async def _(db):
    assert await db.channel("probe.channel").count() == 1


@op("channel.listen")
async def _(db):
    channel = db.channel("probe.channel")
    generator = channel.listen()
    task = asyncio.create_task(anext(generator))
    while not channel._listener_count:
        await asyncio.sleep(0)
    await channel.publish("live")
    assert (await asyncio.wait_for(task, 5)).payload == "live"
    await generator.aclose()


@op("channel.clear")
async def _(db):
    await db.channel("probe.channel").clear()
    assert await db.channel("probe.channel").count() == 0


@op("events.attach")
async def _(db):
    seen = []
    handler = await db.events("observer").attach(
        "custom", lambda event: seen.append(event.payload)
    )
    assert handler is not None
    await db.events("observer").emit("custom", {"n": 1})
    await asyncio.sleep(0.05)
    assert seen == [{"n": 1}]


@op("events.detach")
async def _(db):
    seen = []
    callback = lambda event: seen.append(event.payload)
    await db.events("observer2").attach("custom", callback)
    await db.events("observer2").detach("custom", callback)
    await db.events("observer2").emit("custom", {"n": 1})
    await asyncio.sleep(0.05)
    assert seen == []


@op("events.emit")
async def _(db):
    seen = []
    await db.events("observer3").attach(
        "custom", lambda event: seen.append(event.payload)
    )
    await db.events("observer3").emit("custom", {"n": 1})
    await asyncio.sleep(0.05)
    assert seen == [{"n": 1}]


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
