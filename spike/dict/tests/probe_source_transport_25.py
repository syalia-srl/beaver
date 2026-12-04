#!/usr/bin/env python3
"""Drive the 3.0 sketch wire with the repository's 2.5 source client.

PyPI ``beaver-db==2.5.0`` has no ``RemoteSketch`` and no sketch decorators, so
the only 2.5 client that can reach these routes is the source tree in this
repository. Pass ``--source <repo root>``; the probe puts it first on
``sys.path``, proves ``beaver`` came from there, exercises the async and sync
clients, and prints one JSON object. Any mismatch exits non-zero.
"""

from __future__ import annotations

import argparse
import asyncio
import hashlib
import json
import pathlib
import sys


def digest(path: pathlib.Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


async def run_async(base_url: str, api_key: str) -> dict:
    from beaver.client import AsyncBeaverClient

    checks: dict[str, bool] = {}
    client = AsyncBeaverClient(base_url, api_key=api_key)
    try:
        seen = client.sketch("source25-async", capacity=50_000, error_rate=0.005)
        await seen.clear()
        await seen.add("async-member")
        checks["async_contains"] = await seen.contains("async-member") is True
        checks["async_missing"] = await seen.contains("absent") is False
        checks["async_count"] = await seen.count() >= 1

        wrong = client.sketch("source25-async", capacity=50_000, error_rate=0.02)
        try:
            await wrong.clear()
        except ValueError:
            checks["async_rate_mismatch_refused"] = True
        else:
            checks["async_rate_mismatch_refused"] = False
        checks["async_row_preserved"] = await seen.contains("async-member") is True
    finally:
        await client.close()
    return checks


def run_sync(base_url: str, api_key: str) -> dict:
    from beaver.client import BeaverClient

    checks: dict[str, bool] = {}
    client = BeaverClient(base_url, api_key=api_key)
    try:
        seen = client.sketch("source25-sync", capacity=50_000, error_rate=0.005)
        seen.clear()
        seen.add("sync-member")
        checks["sync_contains"] = seen.contains("sync-member") is True
        checks["sync_missing"] = seen.contains("absent") is False
        checks["sync_count"] = seen.count() >= 1

        wrong = client.sketch("source25-sync", capacity=50_000, error_rate=0.02)
        try:
            wrong.clear()
        except ValueError:
            checks["sync_rate_mismatch_refused"] = True
        else:
            checks["sync_rate_mismatch_refused"] = False
        checks["sync_row_preserved"] = seen.contains("sync-member") is True
    finally:
        client.close()
    return checks


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--source", required=True)
    parser.add_argument("--base-url", required=True)
    parser.add_argument("--api-key", required=True)
    args = parser.parse_args()

    source = pathlib.Path(args.source).resolve()
    sys.path.insert(0, str(source))
    import beaver

    payload = {
        "beaver_file": str(pathlib.Path(beaver.__file__).resolve()),
        "version": beaver.__version__,
        "has_sketch_wire": hasattr(
            __import__(
                "beaver.client", fromlist=["AsyncBeaverClient"]
            ).AsyncBeaverClient,
            "sketch",
        ),
        "source": str(source),
        "sketch_sha256": digest(source / "beaver" / "sketches.py"),
        "client_sha256": digest(source / "beaver" / "client.py"),
        "manager_sha256": digest(source / "beaver" / "manager.py"),
        "checks": {},
    }
    if payload["version"] != "2.5.0":
        print(json.dumps(payload, sort_keys=True))
        return 1
    payload["checks"].update(asyncio.run(run_async(args.base_url, args.api_key)))
    payload["checks"].update(run_sync(args.base_url, args.api_key))
    print(json.dumps(payload, sort_keys=True))
    return 0 if all(payload["checks"].values()) else 1


if __name__ == "__main__":
    raise SystemExit(main())
