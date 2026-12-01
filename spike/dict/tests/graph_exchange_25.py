"""Reference side of the Rust graph exchange test.

Run with a Python that has beaver-db==2.5.0 installed:

    python tests/graph_exchange_25.py write FILE
    python tests/graph_exchange_25.py verify FILE

``write`` leaves graph edges plus unrelated dict, list and log rows. The
out-of-order parents ``z``, ``a`` and ``m`` prove the read order comes from the
primary key, not from insertion order. ``verify`` checks the exact edge order
the Rust engine wrote, its own still-fresh rows, the unrelated data, and adds
one last edge for the Rust side to read.
"""

import asyncio
import sys

from beaver import AsyncBeaverDB


async def write(db):
    graph = db.graph("shared")
    await graph.link("alice", "bob", "follows", {"since": 2020, "note": "café"})
    await graph.link("alice", "carol", "follows", {"since": 2021})
    await graph.link("alice", "carol", "works_with")
    await graph.link("dave", "alice", "follows", {"since": 2019})
    await graph.link("alice", "bob", "blocks", {"why": "duplicate pair"})
    # Parents of one target inserted z, a, m: read back a, m, z.
    await graph.link("z", "order", "L", {"n": 1})
    await graph.link("a", "order", "L", {"n": 2})
    await graph.link("m", "order", "L", {"n": 3})

    await db.dict("shared").set("value", {"kind": "unrelated", "n": 1})
    todo = db.list("todo")
    await todo.push("first")
    await todo.push("second")
    await db.log("audit").log({"actor": "2.5", "n": 1})


async def verify(db):
    graph = db.graph("shared")
    assert await graph.count() == 8, await graph.count()
    replaced = await graph.get("alice", "bob", "follows")
    assert replaced.metadata == {"since": 2022}
    assert await graph.linked("rust", "alice", "linked")
    rust = await graph.get("rust", "alice", "linked")
    assert rust.metadata == {"from": "rust"}
    assert not await graph.linked("alice", "carol", "works_with")

    assert [x async for x in graph.children("alice")] == ["bob", "bob", "carol"]
    assert [x async for x in graph.parents("alice")] == ["dave", "rust"]
    assert [x async for x in graph.parents("order")] == ["a", "m", "z"]
    edges = [(e.target, e.label) async for e in graph.edges("alice")]
    assert edges == [("bob", "blocks"), ("bob", "follows"), ("carol", "follows")]

    assert await db.dict("shared").get("value") == {"kind": "unrelated", "n": 1}
    assert [x async for x in db.list("todo")] == ["first", "second"]
    rows = await db.log("audit").range()
    assert [row.data for row in rows] == [{"actor": "2.5", "n": 1}]

    await graph.link("final", "alice", "closes")


async def main():
    phase, path = sys.argv[1:]
    async with AsyncBeaverDB(path) as db:
        if phase == "write":
            await write(db)
        elif phase == "verify":
            await verify(db)
        else:
            raise SystemExit(f"unknown phase {phase!r}")


asyncio.run(main())
