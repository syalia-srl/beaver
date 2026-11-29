"""Exchange both formats for every ordered client pair, reopening between steps."""

import argparse
import asyncio
from contextlib import AsyncExitStack, closing
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from io import StringIO
import json
import math
import os
import sqlite3

from base64 import b64decode, b64encode
from opfs_fixture import transfer_sqlite
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Thread

if os.environ.get("BEAVER_REFERENCE"):
    from beaver import AsyncBeaverDB
else:
    from beaver_spike import AsyncBeaverDB

VALUES = [
    None,
    False,
    "café",
    {"$serde_json::private::Number": "42"},
    [1, True],
    9007199254740991,
    "",
    ["repeat"],
    ["repeat"],
]

# Blob seeds: empty and non-UTF8 payloads, a nested metadata object, the empty
# key and a repeated key, in insertion order.
BLOBS = [
    {"key": "empty", "data": b"", "metadata": None},
    {"key": "binary", "data": bytes(range(256)), "metadata": {"kind": "raw", "n": 1}},
    {"key": "text", "data": "café ☃".encode(), "metadata": {"tags": ["a", "b"]}},
    {"key": "", "data": b"\x00", "metadata": None},
    {"key": "repeat", "data": b"one", "metadata": None},
]


DOCS = [
    {
        "id": "d0",
        "body": {
            "title": "alpha beta",
            "body": {"text": "gamma delta", "tags": ["alpha", "epsilon"]},
            "n": 1,
        },
        "fts": True,
        "fuzzy": True,
    },
    {
        "id": "d1",
        "body": {"title": "beta gamma", "body": {"text": "alpha here"}, "n": 2},
        "fts": True,
        "fuzzy": True,
    },
    {
        "id": "d2",
        "body": {"title": "café ☃", "body": {"text": "montaña"}, "n": 3},
        "fts": True,
        "fuzzy": True,
    },
    {"id": "d3", "body": {"title": "ALPHA upper", "n": 4}, "fts": True, "fuzzy": True},
    {"id": "d4", "body": {}, "fts": True, "fuzzy": True},
    {"id": "d5", "body": "top level alpha string", "fts": True, "fuzzy": True},
    {
        "id": "d6",
        "body": {"title": "   ", "body": {"text": "alpha   spaced"}},
        "fts": True,
        "fuzzy": True,
    },
    {
        "id": "d7",
        "body": {"title": "nothing", "tags": [1, True, None, "alpha"]},
        "fts": True,
        "fuzzy": True,
    },
    {
        "id": "d8",
        "body": {"title": "alphabet soup", "n": 9.5},
        "fts": True,
        "fuzzy": False,
    },
]


def blob_dump_items(items):
    return [
        {"key": item["key"], "metadata": item["metadata"], "data": item["payload"]}
        for item in items
    ]


def blob_seeds(source):
    return [
        {
            "key": record["key"],
            "metadata": record["metadata"],
            "data": b64encode(record["data"]).decode(),
        }
        for record in BLOBS
    ] + [
        {
            "key": f"producer-{source}",
            "metadata": {"from": source},
            "data": b64encode(source.encode()).decode(),
        }
    ]


async def matrix(clients, native, tmp, modality="list"):
    async with AsyncExitStack() as stack:
        if "js" in clients:
            from playwright.async_api import async_playwright

            root = Path(__file__).resolve().parents[1]
            handler = partial(SimpleHTTPRequestHandler, directory=root)
            server = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), handler))
            Thread(target=server.serve_forever, daemon=True).start()
            stack.callback(server.shutdown)
            pw = await stack.enter_async_context(async_playwright())
            browser = await pw.chromium.launch(executable_path=os.getenv("CHROMIUM"))
            stack.push_async_callback(browser.close)
            page = await browser.new_page()
            await page.goto(f"http://127.0.0.1:{server.server_port}")

        async def invoke(client, action, name, fmt, data=""):
            if client == "js":
                response = await asyncio.wait_for(
                    page.evaluate(
                        """data => new Promise((resolve,reject) => {
                    const w = new Worker('/tests/list_matrix_worker.js',{type:'module'});
                    w.onmessage = e => {w.terminate(); resolve(e.data);};
                    w.onerror = e => {w.terminate(); reject(Error(e.message));};
                    w.postMessage(data);
                })""",
                        dict(
                            action=action,
                            path="/" + name,
                            format=fmt,
                            input=data,
                            modality=modality,
                        ),
                    ),
                    timeout=30,
                )
                if "error" in response:
                    raise AssertionError(response["error"])
                return response["output"]
            path = str(Path(tmp) / name)
            if client == "rust":
                proc = await asyncio.create_subprocess_exec(
                    native,
                    action,
                    path,
                    fmt,
                    stdin=asyncio.subprocess.PIPE,
                    stdout=asyncio.subprocess.PIPE,
                )
                out, _ = await asyncio.wait_for(
                    proc.communicate(data.encode()), timeout=30
                )
                assert proc.returncode == 0, (action, proc.returncode)
                return out.decode()
            db = AsyncBeaverDB(path)
            await db.connect()
            try:
                collection = getattr(db, modality)("records")
                if action == "seed":
                    async with db.transaction():
                        await collection.clear()
                        for value in json.loads(data):
                            if modality == "queue":
                                await collection.put(
                                    value["data"], priority=value["priority"]
                                )
                            elif modality == "log":
                                await collection.log(
                                    value["data"], timestamp=value["timestamp"]
                                )
                            elif modality == "blob":
                                await collection.put(
                                    value["key"],
                                    b64decode(value["data"]),
                                    value["metadata"],
                                )
                            elif modality == "docs":
                                await collection.index(
                                    id=value["id"],
                                    body=value["body"],
                                    fts=value["fts"],
                                    fuzzy=value["fuzzy"],
                                )
                            else:
                                await collection.push(value)
                elif action == "load":
                    await collection.load(
                        StringIO(data), format=fmt, strategy="overwrite"
                    )
                elif action == "dump":
                    buf = StringIO()
                    if modality == "blob":
                        await collection.dump(buf, format=fmt, payload=True)
                    else:
                        await collection.dump(buf, format=fmt)
                    return buf.getvalue()
                elif action == "read":
                    if modality == "queue":
                        return json.dumps(
                            [
                                dict(
                                    priority=v.priority,
                                    timestamp=v.timestamp,
                                    data=v.data,
                                )
                                async for v in collection
                            ]
                        )
                    if modality == "log":
                        return json.dumps(
                            [
                                dict(timestamp=v.timestamp, data=v.data)
                                for v in await collection.range()
                            ]
                        )
                    if modality == "docs":
                        fts = await collection.search("alpha")
                        fuzzy = await collection.search("alphi", fuzzy=True)
                        return json.dumps(
                            {
                                "documents": [
                                    {"id": doc.id, "body": doc.body}
                                    async for doc in collection
                                ],
                                "fts": [[hit.document.id, hit.score] for hit in fts],
                                "fuzzy": [
                                    [hit.document.id, hit.score] for hit in fuzzy
                                ],
                            }
                        )
                    if modality == "blob":
                        records = []
                        async for key in collection.keys():
                            item = await collection.fetch(key)
                            records.append(
                                {
                                    "key": item.key,
                                    "metadata": item.metadata,
                                    "data": b64encode(item.data).decode(),
                                }
                            )
                        return json.dumps(records)
                    return json.dumps([v async for v in collection])
                else:
                    raise ValueError(action)
            finally:
                await db.close()

        def normalise_hits(hits):
            return sorted(
                [
                    [row[0], round(row[1], 9) if row[1] is not None else None]
                    for row in hits
                ]
            )

        def verify_docs(actual, expected):
            documents = {row["id"]: row["body"] for row in actual}
            wanted = {row["id"]: row["body"] for row in expected}
            assert documents == wanted, (documents, wanted)
            assert [row["id"] for row in actual] == sorted(wanted)

        def verify(actual, expected, timestamps=None):
            if modality == "blob":
                assert {row["key"]: row for row in actual} == {
                    row["key"]: row for row in expected
                }, actual
                return
            if modality == "queue":
                assert len(actual) == len(expected)
                for i, row in enumerate(actual):
                    assert set(row) == {"data", "timestamp", "priority"}
                    assert math.isfinite(row["timestamp"]) and row["timestamp"] > 0
                    if timestamps is not None:
                        assert row["timestamp"] == timestamps[i]
                actual = [
                    dict(priority=float(row["priority"]), data=row["data"])
                    for row in actual
                ]

            # Canonical JSON distinguishes false from 0 and true from 1.
            assert json.dumps(actual, sort_keys=True) == json.dumps(
                expected, sort_keys=True
            ), actual

        passed = 0
        if modality == "docs":
            for source in clients:
                name = f"source-{source}.db"
                seeds = [dict(item) for item in DOCS]
                seeds.append(
                    {
                        "id": f"producer-{source}",
                        "body": {"title": f"alpha from {source}", "n": 10},
                        "fts": True,
                        "fuzzy": True,
                    }
                )
                control = [
                    {
                        "id": "control",
                        "body": {"title": "alpha control"},
                        "fts": True,
                        "fuzzy": True,
                    }
                ]
                await invoke(source, "seed", name, "json", json.dumps(seeds))
                rows = json.loads(await invoke(source, "read", name, "json"))
                verify_docs(rows["documents"], seeds)
                expected_fts = normalise_hits(rows["fts"])
                expected_fuzzy = normalise_hits(rows["fuzzy"])
                assert expected_fts, "the seed must match the full-text query"
                assert expected_fuzzy, "the seed must match the fuzzy query"
                for fmt in ("json", "jsonl"):
                    payload = await invoke(source, "dump", name, fmt)
                    if fmt == "json":
                        envelope = json.loads(payload)
                        assert envelope["metadata"]["count"] == len(seeds)
                        assert [item["id"] for item in envelope["items"]] == sorted(
                            item["id"] for item in seeds
                        )
                    for dest in clients:
                        target = f"target-{source}-{dest}-{fmt}.db"
                        if dest == "js":
                            target = "browser-target.db"
                        await invoke(dest, "seed", target, fmt, json.dumps(control))
                        await invoke(dest, "load", target, fmt, payload)
                        read = json.loads(await invoke(dest, "read", target, fmt))
                        verify_docs(read["documents"], seeds)
                        # Load rebuilds full text only; trigram rows are not
                        # part of a dump, as in 2.5.
                        assert normalise_hits(read["fts"]) == expected_fts, read["fts"]
                        assert read["fuzzy"] == [], read["fuzzy"]
                        passed += 1
                        print(f"{source} -> {dest} ({fmt}): passed", flush=True)
                if source == "js":
                    contents = bytes(await transfer_sqlite(page, path="/" + name))
                else:
                    path = Path(tmp) / name
                    with closing(sqlite3.connect(path)) as sql:
                        assert sql.execute("PRAGMA journal_mode=DELETE").fetchone() == (
                            "delete",
                        )
                    contents = path.read_bytes()
                for dest in clients:
                    target = "file-target.db"
                    if dest == "js":
                        await invoke(dest, "seed", target, "json", json.dumps(control))
                        await transfer_sqlite(page, list(contents), "/" + target)
                    else:
                        (Path(tmp) / target).write_bytes(contents)
                    read = json.loads(await invoke(dest, "read", target, "json"))
                    verify_docs(read["documents"], seeds)
                    assert normalise_hits(read["fts"]) == expected_fts, read["fts"]
                    assert normalise_hits(read["fuzzy"]) == expected_fuzzy, read[
                        "fuzzy"
                    ]
                    passed += 1
                    print(f"{source} -> {dest} (SQLite): passed", flush=True)
            assert passed == len(clients) ** 2 * 3
            print(f"{passed} ordered exchange cases passed")
            return

        for source in clients:
            name = f"source-{source}.db"
            expected = [*VALUES, {"producer": source}]
            seeds = expected
            control = ["destination control"]
            if modality == "blob":
                seeds = blob_seeds(source)
                expected = seeds
                control = [
                    {
                        "key": "control",
                        "metadata": None,
                        "data": b64encode(b"destination control").decode(),
                    }
                ]
            if modality == "queue":
                seeds = [
                    dict(priority=(1.5, -2.25, 0.0)[i % 3], data=value)
                    for i, value in enumerate(expected)
                ]
                expected = sorted(seeds, key=lambda row: row["priority"])
                control = [dict(priority=0, data="destination control")]
            elif modality == "log":
                # Backdated records and fractional seconds make loss of ordering
                # or timestamp precision visible to every destination.
                seeds = [
                    dict(timestamp=(-1 if i % 2 else 1) * (i + 0.25), data=value)
                    for i, value in enumerate(expected)
                ]
                # The second seed already occupies -1.25. A row between it and
                # the next microsecond must keep its own timestamp on every host.
                start = seeds[1]["timestamp"]
                between = dict(timestamp=start + 0.5e-6, data="between microsteps")
                duplicate = dict(timestamp=start, data="backdated duplicate")
                expected = sorted(
                    [*seeds, between, dict(duplicate, timestamp=start + 1e-6)],
                    key=lambda row: row["timestamp"],
                )
                seeds.extend([between, duplicate])
                control = [dict(timestamp=1000.25, data="destination control")]
            await invoke(source, "seed", name, "json", json.dumps(seeds))
            rows = json.loads(await invoke(source, "read", name, "json"))
            verify(rows, expected)
            timestamps = (
                [row["timestamp"] for row in rows] if modality == "queue" else None
            )
            for fmt in ("json", "jsonl"):
                payload = await invoke(source, "dump", name, fmt)
                if fmt == "json":
                    envelope = json.loads(payload)
                    assert envelope["metadata"]["count"] == len(expected)
                    items = envelope["items"]
                    if modality == "blob":
                        items = blob_dump_items(items)
                    verify(items, expected, timestamps)
                else:
                    items = [json.loads(line) for line in payload.splitlines()]
                    if modality == "blob":
                        items = blob_dump_items(items)
                    verify(items, expected, timestamps)
                for dest in clients:
                    target = f"target-{source}-{dest}-{fmt}.db"
                    if dest == "js":
                        target = "browser-target.db"
                    await invoke(dest, "seed", target, fmt, json.dumps(control))
                    await invoke(dest, "load", target, fmt, payload)
                    verify(
                        json.loads(await invoke(dest, "read", target, fmt)), expected
                    )
                    passed += 1
                    print(f"{source} -> {dest} ({fmt}): passed", flush=True)
            # Every writer is closed here. A SQLite file handed to a different
            # host must be self-contained; use DELETE journal mode for OPFS.
            if source == "js":
                contents = bytes(await transfer_sqlite(page, path="/" + name))
            else:
                path = Path(tmp) / name
                with closing(sqlite3.connect(path)) as sql:
                    assert sql.execute("PRAGMA journal_mode=DELETE").fetchone() == (
                        "delete",
                    )
                contents = path.read_bytes()
            for dest in clients:
                target = "file-target.db"
                if dest == "js":
                    await invoke(dest, "seed", target, "json", json.dumps(control))
                    await transfer_sqlite(page, list(contents), "/" + target)
                else:
                    (Path(tmp) / target).write_bytes(contents)
                verify(
                    json.loads(await invoke(dest, "read", target, "json")),
                    expected,
                    timestamps,
                )
                passed += 1
                print(f"{source} -> {dest} (SQLite): passed", flush=True)
        assert passed == len(clients) ** 2 * 3
        print(f"{passed} ordered exchange cases passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_binary", type=Path)
    parser.add_argument(
        "--modality",
        choices=("list", "queue", "log", "blob", "docs"),
        default="list",
    )
    parser.add_argument(
        "--clients",
        nargs="+",
        choices=("rust", "python", "js"),
        default=("rust", "python", "js"),
    )
    args = parser.parse_args()
    with TemporaryDirectory() as tmp:
        asyncio.run(
            matrix(args.clients, str(args.rust_binary.resolve()), tmp, args.modality)
        )
