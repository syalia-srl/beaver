#!/usr/bin/env python3
"""Drive a 3.0 server with the installed 2.5 remote client.

Run with the interpreter that has ``beaver-db==2.5.0`` installed:

    "$BEAVER_25_PYTHON" tests/probe_transport_25.py \
        --base-url http://127.0.0.1:PORT --api-key TOKEN

It prints one JSON object and exits non-zero on any mismatch. The test suite
skips it when no 2.5 interpreter is configured.
"""

from __future__ import annotations

import argparse
import asyncio
import json


async def run(base_url: str, api_key: str) -> dict:
    from beaver.client import AsyncBeaverClient
    from beaver.errors import BeaverRemoteError

    client = AsyncBeaverClient(base_url, api_key=api_key)
    checks: dict[str, bool] = {}
    try:
        remote = client.dict("compat25")
        await remote.clear()
        await remote.set("alpha", {"n": 1})
        checks["dict_get"] = await remote.get("alpha") == {"n": 1}
        checks["dict_fetch_default"] = await remote.fetch("missing", 7) == 7
        checks["dict_contains"] = await remote.contains("alpha") is True
        checks["dict_count"] = await remote.count() == 1
        await remote.set("ttl", "soon", ttl_seconds=60)
        checks["dict_pop"] = await remote.pop("ttl") == "soon"
        await remote.delete("alpha")
        try:
            await remote.get("alpha")
        except KeyError:
            checks["dict_missing_key"] = True
        else:
            checks["dict_missing_key"] = False
        await remote.clear()
        checks["dict_clear"] = await remote.count() == 0

        values = client.list("compat25-list")
        await values.clear()
        checks["list_empty_count"] = await values.count() == 0
        await values.push(2)
        await values.push(3)
        await values.prepend(1)
        await values.insert(1, 9)
        checks["list_order"] = [await values.get(index) for index in range(4)] == [
            1,
            9,
            2,
            3,
        ]
        checks["list_contains"] = await values.contains(9) is True
        checks["list_missing_contains"] = await values.contains(8) is False
        checks["list_count"] = await values.count() == 4
        await values.set(0, 7)
        checks["list_set"] = await values.get(0) == 7
        checks["list_pop"] = await values.pop() == 3
        checks["list_deque"] = await values.deque() == 7
        await values.delete(0)
        checks["list_delete"] = await values.count() == 1
        await values.clear()
        checks["list_clear"] = await values.count() == 0

        queue = client.queue("compat25-queue")
        await queue.clear()
        checks["queue_empty_peek"] = await queue.peek() is None
        await queue.put({"n": 2}, 2)
        await queue.put({"n": 1}, 1)
        peeked = await queue.peek()
        checks["queue_peek"] = (
            peeked["priority"] == 1.0
            and peeked["data"] == {"n": 1}
            and "timestamp" in peeked
        )
        checks["queue_count"] = await queue.count() == 2
        first = await queue.get()
        checks["queue_get"] = first["priority"] == 1.0 and first["data"] == {"n": 1}
        second = await queue.get(block=False)
        checks["queue_get_default"] = second["data"] == {"n": 2}
        try:
            await queue.get(block=False)
        except BeaverRemoteError:
            checks["queue_empty_error"] = True
        else:
            checks["queue_empty_error"] = False
        try:
            await queue.get(timeout=0.05)
        except TimeoutError:
            checks["queue_timeout"] = True
        else:
            checks["queue_timeout"] = False
        await queue.clear()
        checks["queue_clear"] = await queue.count() == 0

        log = client.log("compat25-log")
        await log.clear()
        checks["log_empty_range"] = await log.range() == []
        await log.log({"n": 2}, timestamp=20.0)
        await log.log({"n": 1}, timestamp=10.0)
        rows = await log.range()
        checks["log_order"] = [row["timestamp"] for row in rows] == [10.0, 20.0]
        checks["log_fields"] = all(set(row) == {"timestamp", "data"} for row in rows)
        limited = await log.range(start=10.0, end=20.0, limit=1)
        checks["log_range"] = len(limited) == 1 and limited[0]["data"] == {"n": 1}
        checks["log_count"] = await log.count() == 2
        await log.clear()
        checks["log_clear"] = await log.count() == 0
    finally:
        await client.close()
    return checks


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--base-url", required=True)
    parser.add_argument("--api-key", required=True)
    args = parser.parse_args()
    checks = asyncio.run(run(args.base_url, args.api_key))
    print(json.dumps({"checks": checks}, sort_keys=True))
    return 0 if all(checks.values()) else 1


if __name__ == "__main__":
    raise SystemExit(main())
