"""Disposable authenticated read-only server for the external consumer fixture.

The writable seed open and the served read-only open both use the installed
`beaver` package. The bearer token is read from the environment so it never
appears in the process arguments or in this file.
"""

from __future__ import annotations

import argparse
import asyncio
import json
import os

import uvicorn

from beaver.core import AsyncBeaverDB
from beaver.server import create_app


async def serve(args: argparse.Namespace) -> None:
    seed = AsyncBeaverDB(args.db)
    await seed.connect()
    try:
        await seed.dict("remote-consumer-readonly").set(
            "seed", json.loads('"seed-value"'), None
        )
    finally:
        await seed.close()

    db = AsyncBeaverDB(args.db, read_only=True)
    await db.connect()
    try:
        app = create_app(db, api_key=os.environ.get("BEAVER_API_KEY") or None)
        config = uvicorn.Config(
            app, host=args.host, port=args.port, log_level="warning"
        )
        await uvicorn.Server(config).serve()
    finally:
        await db.close()


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--db", required=True)
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, required=True)
    asyncio.run(serve(parser.parse_args()))


if __name__ == "__main__":
    main()
