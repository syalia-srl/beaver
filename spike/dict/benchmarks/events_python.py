"""Event benchmark for an installed Python release.

Run with the Python that owns the distribution:

    python benchmarks/events_python.py beaver 2.5.0 /tmp/events-25.db 2000
    python benchmarks/events_python.py beaver_spike 0.1.0 /tmp/events-30.db 2000

One JSON object per line, no hostnames, user names or private paths.
`artifact_sha256` and `artifact` are the wheel that was installed, passed on the
command line when known; the version and interpreter come from the running
package.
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


def digest(path):
    if not path:
        return None
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def commit():
    try:
        import subprocess

        return subprocess.run(
            ["git", "rev-parse", "--short", "HEAD"],
            capture_output=True,
            text=True,
            check=True,
        ).stdout.strip()
    except Exception:
        return "unknown"


async def wait_count(values, count, timeout=120.0):
    deadline = time.monotonic() + timeout
    while len(values) < count:
        if time.monotonic() > deadline:
            raise AssertionError(f"only {len(values)} of {count} events arrived")
        await asyncio.sleep(0.001)


async def main(module_name, path, emits, artifact):
    module = importlib.import_module(module_name)
    db = module.AsyncBeaverDB(path)
    await db.connect()
    try:
        print(
            json.dumps(
                {
                    "case": "provenance",
                    "package": module_name,
                    "version": getattr(module, "__version__", "unknown"),
                    "artifact": Path(artifact).name if artifact else None,
                    "artifact_sha256": digest(artifact),
                    "commit": commit(),
                    "python": platform.python_version(),
                    "sqlite": sqlite3.sqlite_version,
                    "platform": f"{platform.system().lower()}-{platform.machine()}",
                }
            ),
            flush=True,
        )

        # One bus, no listener: the cost of the write and the channel row.
        bus = db.events("emit")
        samples = []
        start = time.perf_counter()
        for index in range(emits):
            before = time.perf_counter()
            await bus.emit("tick", {"actor": "bench", "value": index})
            samples.append((time.perf_counter() - before) * 1_000)
        elapsed = time.perf_counter() - start
        print(
            json.dumps(
                {
                    "case": "emit_one_bus",
                    "operations": emits,
                    "seconds": elapsed,
                    "per_second": emits / elapsed,
                    "p50_ms": percentile(samples, 0.50),
                    "p95_ms": percentile(samples, 0.95),
                }
            ),
            flush=True,
        )

        # One listener: emit a burst and wait for every callback.
        bus = db.events("dispatch")
        seen = []

        async def collect(event):
            seen.append(event.payload)

        await bus.attach("tick", collect)
        start = time.perf_counter()
        for index in range(emits):
            await bus.emit("tick", {"actor": "bench", "value": index})
        await wait_count(seen, emits)
        elapsed = time.perf_counter() - start
        print(
            json.dumps(
                {
                    "case": "emit_and_dispatch",
                    "events": emits,
                    "seconds": elapsed,
                    "per_second": emits / elapsed,
                }
            ),
            flush=True,
        )

        # Two listeners on one bus.
        bus = db.events("fanout")
        first, second = [], []

        async def one(event):
            first.append(event.payload)

        async def two(event):
            second.append(event.payload)

        await bus.attach("tick", one)
        await bus.attach("tick", two)
        start = time.perf_counter()
        for index in range(emits):
            await bus.emit("tick", {"actor": "bench", "value": index})
        await wait_count(first, emits)
        await wait_count(second, emits)
        elapsed = time.perf_counter() - start
        print(
            json.dumps(
                {
                    "case": "fanout_two_handlers",
                    "events": emits,
                    "handlers": 2,
                    "seconds": elapsed,
                    "per_second": (emits * 2) / elapsed,
                }
            ),
            flush=True,
        )
    finally:
        await db.close()


if __name__ == "__main__":
    package, version, path, count = sys.argv[1:5]
    artifact = sys.argv[5] if len(sys.argv) > 5 else None
    asyncio.run(main(package, path, int(count), artifact))
