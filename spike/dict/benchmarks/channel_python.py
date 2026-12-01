"""Channel benchmark for an installed Python release.

Run with the Python that owns the distribution:

    python benchmarks/channel_python.py beaver 2.5.0 /tmp/channel-25.db 2000
    python benchmarks/channel_python.py beaver_spike 0.1.0 /tmp/channel-30.db 2000

One JSON object per line, no hostnames or private paths. `artifact_sha256` and
`artifact` are the wheel that was installed, passed on the command line when
known; the version and interpreter come from the running package.
"""

import asyncio
import hashlib
import importlib
import json
import platform
import sqlite3
import sys
import time
from pathlib import Path


def percentile(values, fraction):
    values = sorted(values)
    return values[round((len(values) - 1) * fraction)]


def cpu_model():
    try:
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                return line.split(":", 1)[1].strip()
    except OSError:
        pass
    return platform.processor() or "unknown"


def digest(path):
    if not path:
        return None
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


async def wait_registered(db, channel, module_name):
    deadline = time.monotonic() + 30
    if module_name == "beaver":
        engine = await db.pubsub_engine()
        while not engine._listeners.get(channel._name):
            if time.monotonic() > deadline:
                raise AssertionError("the subscription never registered")
            await asyncio.sleep(0.005)
    else:
        while not channel._listener_count:
            if time.monotonic() > deadline:
                raise AssertionError("the subscription never registered")
            await asyncio.sleep(0)


async def main(module_name, path, publishes, listened, artifact):
    module = importlib.import_module(module_name)
    db = module.AsyncBeaverDB(path)
    await db.connect()
    try:
        provenance = {
            "case": "provenance",
            "package": module_name,
            "version": getattr(module, "__version__", "unknown"),
            "artifact": Path(artifact).name if artifact else None,
            "artifact_sha256": digest(artifact),
            "python": platform.python_version(),
            "sqlite": sqlite3.sqlite_version,
            "cpu": cpu_model(),
        }
        print(json.dumps(provenance), flush=True)

        channel = db.channel("bench")
        payload = {"actor": "bench", "kind": "event", "value": 42}
        samples = []
        start = time.perf_counter()
        for _ in range(publishes):
            before = time.perf_counter()
            await channel.publish(payload)
            samples.append((time.perf_counter() - before) * 1_000)
        elapsed = time.perf_counter() - start
        print(
            json.dumps(
                {
                    "case": "publish_one_channel",
                    "operations": publishes,
                    "seconds": elapsed,
                    "per_second": publishes / elapsed,
                    "p50_ms": percentile(samples, 0.50),
                    "p95_ms": percentile(samples, 0.95),
                    "rows": await channel.count(),
                }
            ),
            flush=True,
        )

        for _ in range(3):
            await channel.history(100)
            await channel.count()
        history_samples = []
        for _ in range(20):
            start = time.perf_counter()
            history = await channel.history(100)
            history_samples.append((time.perf_counter() - start) * 1_000)
        count_samples = []
        for _ in range(20):
            start = time.perf_counter()
            count = await channel.count()
            count_samples.append((time.perf_counter() - start) * 1_000)
        print(
            json.dumps(
                {
                    "case": "history_and_count",
                    "rows": count,
                    "history_100_ms": percentile(history_samples, 0.50),
                    "history_100_p95_ms": percentile(history_samples, 0.95),
                    "history_100_len": len(history),
                    "count_ms": percentile(count_samples, 0.50),
                    "count_p95_ms": percentile(count_samples, 0.95),
                }
            ),
            flush=True,
        )

        live = db.channel("live")
        received = []

        async def consume():
            async for message in live.listen():
                received.append(message.payload)
                if len(received) >= listened:
                    break

        task = asyncio.create_task(consume())
        await wait_registered(db, live, module_name)
        start = time.perf_counter()
        for index in range(listened):
            await live.publish(index)
        published = time.perf_counter() - start
        await asyncio.wait_for(task, 60)
        elapsed = time.perf_counter() - start
        print(
            json.dumps(
                {
                    "case": "publish_and_listen",
                    "messages": listened,
                    "publish_seconds": published,
                    "deliver_seconds": elapsed - published,
                    "end_to_end_seconds": elapsed,
                    "per_second": listened / elapsed,
                    "received": len(received),
                }
            ),
            flush=True,
        )
    finally:
        await db.close()


if __name__ == "__main__":
    module_name = sys.argv[1]
    path = sys.argv[2]
    publishes = int(sys.argv[3]) if len(sys.argv) > 3 else 2000
    listened = int(sys.argv[4]) if len(sys.argv) > 4 else 500
    artifact = sys.argv[5] if len(sys.argv) > 5 else None
    asyncio.run(main(module_name, path, publishes, listened, artifact))
