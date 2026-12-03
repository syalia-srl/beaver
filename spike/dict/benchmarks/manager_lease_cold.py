"""Measure installed wheels with no event subscribers and with an external lease.

Usage: python manager_lease_cold.py out.json \
  main:SHA:PYTHON:WHEEL wrapped:SHA:PYTHON:WHEEL head:SHA:PYTHON:WHEEL
"""

import asyncio
import hashlib
import json
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path


async def sample(path, iterations, holds):
    from beaver_spike import AsyncBeaverDB

    results = {}
    async with AsyncBeaverDB(path) as db, AsyncBeaverDB(path) as peer:
        dictionary, collection, queue = (
            db.dict("cold"),
            db.list("cold"),
            db.queue("cold"),
        )
        cases = {
            "dict.set": lambda i: dictionary.set(f"key-{i}", i),
            "list.push": collection.push,
            "queue.put": lambda i: queue.put(i, 0),
        }
        for case, write in cases.items():
            for i in range(50):
                await write(-i)
            start = time.perf_counter_ns()
            for i in range(iterations):
                await write(i)
            elapsed = time.perf_counter_ns() - start

            async def timed_write(i):
                await write(i)
                return time.perf_counter_ns()

            latencies = []
            completed_under_lease = 0
            lock = peer.lock(f"__internal_lock__{case.split('.')[0]}__cold")
            for i in range(holds):
                async with lock:
                    begin = time.perf_counter_ns()
                    pending = asyncio.create_task(timed_write(iterations + i))
                    await asyncio.sleep(0.02)
                    completed_under_lease += pending.done()
                latencies.append((await pending - begin) / 1e6)
            results[case] = {
                "writes_per_second": iterations * 1e9 / elapsed,
                "hold_ms": 20,
                "latency_ms": latencies,
                "completed_under_lease": completed_under_lease,
            }
    return results


def paired(output, sides, rounds=6, iterations=4000, holds=8):
    runs = []
    provenance = {}
    for specification in sides:
        label, commit, python, wheel = specification.split(":", 3)
        provenance[label] = {
            "commit": commit,
            "python": str(Path(python).absolute()),
            "wheel": str(Path(wheel).absolute()),
            "sha256": hashlib.sha256(Path(wheel).read_bytes()).hexdigest(),
        }
    labels = list(provenance)
    with tempfile.TemporaryDirectory(prefix="manager-lease-cold-") as directory:
        for index in range(rounds):
            order = labels[index % len(labels) :] + labels[: index % len(labels)]
            if index >= len(labels):
                order.reverse()
            for label in order:
                path = Path(directory) / f"{index}-{label}.db"
                command = [
                    provenance[label]["python"],
                    str(Path(__file__).absolute()),
                    "--sample",
                    str(path),
                    str(iterations),
                    str(holds),
                ]
                result = subprocess.run(
                    command, cwd=directory, capture_output=True, check=True, text=True
                )
                runs.append(
                    {"round": index + 1, "side": label, **json.loads(result.stdout)}
                )
    summary = {}
    for case in ("dict.set", "list.push", "queue.put"):
        summary[case] = {}
        for label in labels:
            samples = [run[case] for run in runs if run["side"] == label]
            summary[case][label] = {
                "median_writes_per_second": statistics.median(
                    row["writes_per_second"] for row in samples
                ),
                "median_contested_ms": statistics.median(
                    ms for row in samples for ms in row["latency_ms"]
                ),
                "completed_under_lease": sum(
                    row["completed_under_lease"] for row in samples
                ),
                "contested_operations": holds * rounds,
            }
    for case in summary:
        per_round = {}
        for run in runs:
            per_round.setdefault(run["round"], {})[run["side"]] = run[case][
                "writes_per_second"
            ]
        summary[case]["paired_head_over_main"] = statistics.median(
            rates["head"] / rates["main"] for rates in per_round.values()
        )
        summary[case]["paired_head_over_wrapped"] = statistics.median(
            rates["head"] / rates["wrapped"] for rates in per_round.values()
        )
    Path(output).write_text(
        json.dumps(
            {
                "provenance": provenance,
                "rounds": rounds,
                "iterations": iterations,
                "contested_per_round": holds,
                "runs": runs,
                "summary": summary,
            },
            indent=2,
        )
        + "\n"
    )
    print(json.dumps(summary, indent=2))
    print(f"{len(runs)} paired samples")


if __name__ == "__main__":
    if sys.argv[1] == "--sample":
        print(
            json.dumps(
                asyncio.run(sample(sys.argv[2], int(sys.argv[3]), int(sys.argv[4])))
            )
        )
    else:
        paired(sys.argv[1], sys.argv[2:])
