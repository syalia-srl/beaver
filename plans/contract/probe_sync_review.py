"""Measure event routing and an archived sketch with installed wheels."""

import argparse
import asyncio
import hashlib
import inspect
import json
import sqlite3
from contextlib import closing
from importlib.metadata import version
from pathlib import Path
from threading import Event


def event_bus(db, released):
    bus = db.events("p")
    portal = db.events("events:p")
    signatures = {
        name: str(inspect.signature(getattr(bus, name)))
        for name in ("on", "off", "attach", "detach")
    }
    for name in ("on", "off"):
        assert signatures[name] == (
            "(*args, **kwargs)" if released else "(event, callback)"
        )

    hits = []
    direct, routed = Event(), Event()

    def callback(event):
        hits.append(event.payload)

    handler = bus.on(event="x", callback=callback)
    assert callable(handler.off)
    assert inspect.iscoroutinefunction(handler.off) == released
    bus.on("x", callback)  # Duplicate registration is idempotent.
    bus.attach("x", lambda _: direct.set())
    bus.on("x", lambda _: routed.set())
    bus.emit("x", "direct")
    assert direct.wait(2) and hits == []
    portal.emit("x", "routed")
    assert routed.wait(2) and hits == ["routed"]
    assert bus.off(event="x", callback=callback) is None
    assert bus.off("x", callback) is None
    routed.clear()
    portal.emit("x", "removed")
    assert routed.wait(2) and hits == ["routed"]
    return {"signatures": signatures, "handler_off_async": released, "hits": hits}


def released_probe(path):
    from beaver import BeaverDB

    assert version("beaver-db") == "2.5.0"
    with BeaverDB(str(path)) as db:
        sketch = db.sketch("archived")
        sketch.add("old")
        assert sketch.count() == 1 and sketch.contains("old")
        events = event_bus(db, released=True)
    with closing(sqlite3.connect(path)) as sql:
        assert sql.execute("pragma wal_checkpoint(truncate)").fetchone()[0] == 0
    return {
        "version": version("beaver-db"),
        "events": events,
        "count": 1,
        "string_member": True,
    }


def native_probe(path):
    from beaver_spike import AsyncBeaverDB, BeaverDB

    with BeaverDB(":memory:") as db:
        events = event_bus(db, released=False)

    async def async_sketch(sealed, encoding):
        async with AsyncBeaverDB(path, read_only=True, sealed=sealed) as db:
            sketch = db.sketch("archived", encoding=encoding)
            return [
                await sketch.count(),
                await sketch.contains("old"),
                await sketch.contains(b'"old"'),
            ]

    initial = hashlib.sha256(path.read_bytes()).hexdigest()
    archived = {}
    for sealed in (False, True):
        for encoding in ("raw", "json"):
            with BeaverDB(path, read_only=True, sealed=sealed) as db:
                sketch = db.sketch("archived", encoding=encoding)
                sync = [
                    sketch.count(),
                    sketch.contains("old"),
                    sketch.contains(b'"old"'),
                ]
            assert (
                sync == asyncio.run(async_sketch(sealed, encoding)) == [1, False, True]
            )
            assert hashlib.sha256(path.read_bytes()).hexdigest() == initial
            archived[f"sealed={sealed}, encoding={encoding}"] = sync
    return {
        "version": version("beaver-dict-spike"),
        "events": events,
        "archived_count_string_member_json_bytes_member": archived,
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("binding", choices=("released", "native"))
    parser.add_argument("database", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    probe = released_probe if args.binding == "released" else native_probe
    report = json.dumps(probe(args.database), indent=2)
    args.output.write_text(report + "\n")
    print(report)


if __name__ == "__main__":
    main()
