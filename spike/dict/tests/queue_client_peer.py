"""Mixed-process queue peer for producer/consumer and crash testing.

Examples:
  queue_client_peer.py --db shared.db --queue race --role produce \
      --id py --count 40 --ready ready-py --start start
  queue_client_peer.py --db shared.db --queue race --role consume \
      --count 80 --timeout 30 --output delivered-py --ready ready-py --start start
  queue_client_peer.py --db shared.db --queue race --role raw-produce \
      --count 40 --ready ready-raw --start start

Roles:
  produce      Put COUNT JSON strings named ID:N through the Python adapter.
  consume      Remove COUNT items with a blocking deadline and write one per line.
  raw-produce  Insert COUNT JSON strings through the Python sqlite3 module.
  hold         Open a write transaction, put one uncommitted item, touch READY,
               then wait until the process is killed.
"""

import argparse
import asyncio
import json
import sqlite3
import time
from pathlib import Path

from beaver_spike import AsyncBeaverDB


def touch(path):
    if path:
        Path(path).write_text("", encoding="utf-8")


def wait_for(path):
    if path:
        while not Path(path).exists():
            time.sleep(0.005)


async def produce(args):
    touch(args.ready)
    wait_for(args.start)
    async with AsyncBeaverDB(args.db) as db:
        queue = db.queue(args.queue)
        for index in range(args.count):
            await queue.put(f"{args.id}:{index}", priority=index * -0.25)


async def consume(args):
    touch(args.ready)
    wait_for(args.start)
    delivered = []
    async with AsyncBeaverDB(args.db) as db:
        queue = db.queue(args.queue)
        for _ in range(args.count):
            delivered.append((await queue.get(timeout=args.timeout)).data)
    if args.output:
        Path(args.output).write_text(
            "".join(f"{item}\n" for item in delivered), encoding="utf-8"
        )


def raw_produce(args):
    touch(args.ready)
    wait_for(args.start)
    with sqlite3.connect(args.db) as connection:
        connection.execute(
            "CREATE TABLE IF NOT EXISTS __beaver_priority_queues__("
            "queue_name TEXT NOT NULL, priority REAL NOT NULL, "
            "timestamp REAL NOT NULL, data TEXT NOT NULL)"
        )
        connection.execute(
            "CREATE INDEX IF NOT EXISTS idx_priority_queue_order "
            "ON __beaver_priority_queues__(queue_name, priority ASC, timestamp ASC)"
        )
        connection.executemany(
            "INSERT INTO __beaver_priority_queues__ VALUES (?,?,?,?)",
            [
                (
                    args.queue,
                    index * -0.25,
                    time.time(),
                    json.dumps(f"raw:{index}"),
                )
                for index in range(args.count)
            ],
        )


async def hold(args):
    async with AsyncBeaverDB(args.db) as db:
        async with db.transaction():
            await db.queue(args.queue).put("uncommitted", priority=-2.0)
            touch(args.ready)
            await asyncio.Event().wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--db", required=True)
    parser.add_argument("--queue", required=True)
    parser.add_argument(
        "--role", required=True, choices=["produce", "consume", "raw-produce", "hold"]
    )
    parser.add_argument("--id", default="py")
    parser.add_argument("--count", type=int, default=1)
    parser.add_argument("--timeout", type=float, default=30)
    parser.add_argument("--ready")
    parser.add_argument("--start")
    parser.add_argument("--output")
    args = parser.parse_args()
    if args.role == "raw-produce":
        raw_produce(args)
    else:
        asyncio.run(
            {
                "produce": produce,
                "consume": consume,
                "hold": hold,
            }[
                args.role
            ](args)
        )


if __name__ == "__main__":
    main()
