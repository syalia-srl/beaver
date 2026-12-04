#!/usr/bin/env python3
"""Drive a 3.0 dictionary server with the installed 2.5 remote client.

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

    client = AsyncBeaverClient(base_url, api_key=api_key)
    checks: dict[str, bool] = {}
    try:
        remote = client.dict("compat25")
        await remote.clear()
        await remote.set("alpha", {"n": 1})
        checks["get"] = await remote.get("alpha") == {"n": 1}
        checks["fetch_default"] = await remote.fetch("missing", 7) == 7
        checks["contains"] = await remote.contains("alpha") is True
        checks["count"] = await remote.count() == 1
        await remote.set("ttl", "soon", ttl_seconds=60)
        checks["pop"] = await remote.pop("ttl") == "soon"
        await remote.delete("alpha")
        try:
            await remote.get("alpha")
        except KeyError:
            checks["missing_key"] = True
        else:
            checks["missing_key"] = False
        await remote.clear()
        checks["clear"] = await remote.count() == 0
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
