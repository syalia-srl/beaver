"""Compare the installed 3.0 lock wheel with released Beaver 2.5.

The same operations run through both installed wheels. Every trial owns its
process and its database file; the driver alternates the backend order between
rounds, warms each case before timing it and reports p50/p95 over repeated
runs. The native engine figures come from ``examples/lock_bench.rs`` and are
labelled ``engine=native``; these numbers are the whole installed call path.

    python benchmarks/lock_python.py --python25 /path/to/beaver-2.5/bin/python \
        --python30 /path/to/beaver-3.0/bin/python \
        --out benchmarks/results/lock-python.jsonl

Each backend can also be run alone, which is how the driver calls itself:

    python benchmarks/lock_python.py --backend spike
"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
from pathlib import Path

CASES = ("acquire-release", "renew", "wait-for-holder")


def percentile(values: list[float], fraction: float) -> float:
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(len(ordered) * fraction))]


async def worker(backend: str, n: int, waits: int, nonce: str) -> dict:
    if backend == "spike":
        from beaver_spike import AsyncBeaverDB
    else:
        from beaver import AsyncBeaverDB

    directory = Path(tempfile.mkdtemp(dir=os.environ.get("BEAVER_BENCH_DIR") or None))
    path = directory / f"{backend}-{nonce}.db"
    try:
        async with AsyncBeaverDB(path) as db:
            lock = db.lock("bench", poll_interval=0.002)

            async def acquire_release(index: int) -> None:
                await lock.acquire(block=False)
                await lock.release()

            for index in range(min(n, 100)):
                await acquire_release(index)
            runs = []
            for _ in range(3):
                latencies = []
                for index in range(n):
                    started = asyncio.get_running_loop().time()
                    await acquire_release(index)
                    latencies.append(
                        (asyncio.get_running_loop().time() - started) * 1e6
                    )
                runs.append(latencies)
            cases = {
                "acquire-release": summarize([v for run in runs for v in run], runs)
            }

            renew_lock = db.lock("renew", lock_ttl=60, poll_interval=0.002)
            await renew_lock.acquire()
            runs = []
            for _ in range(3):
                latencies = []
                for index in range(n):
                    started = asyncio.get_running_loop().time()
                    assert await renew_lock.renew(60)
                    latencies.append(
                        (asyncio.get_running_loop().time() - started) * 1e6
                    )
                runs.append(latencies)
            await renew_lock.release()
            cases["renew"] = summarize([v for run in runs for v in run], runs)

            holder = db.lock("wait", lock_ttl=60, poll_interval=0.002)
            runs = []
            for _ in range(3):
                latencies = []
                for index in range(waits):
                    held = asyncio.Event()

                    async def release_soon() -> None:
                        # A lock belongs to the task that acquired it, so the
                        # holder has to release its own row from its own task.
                        assert await holder.acquire(block=False)
                        held.set()
                        await asyncio.sleep(0.001)
                        await holder.release()

                    releaser = asyncio.create_task(release_soon())
                    await held.wait()
                    waiter = db.lock(
                        "wait", timeout=5, lock_ttl=60, poll_interval=0.002
                    )
                    started = asyncio.get_running_loop().time()
                    assert await waiter.acquire()
                    latencies.append(
                        (asyncio.get_running_loop().time() - started) * 1e6
                    )
                    await waiter.release()
                    await releaser
                runs.append(latencies)
            cases["wait-for-holder"] = summarize([v for run in runs for v in run], runs)
        return {
            "backend": backend,
            "nonce": nonce,
            "n": n,
            "waits": waits,
            "cases": cases,
        }
    finally:
        shutil.rmtree(directory, ignore_errors=True)


def summarize(merged: list[float], runs: list[list[float]]) -> dict:
    return {
        "n": len(merged),
        "p50_us": round(percentile(merged, 0.50), 2),
        "p95_us": round(percentile(merged, 0.95), 2),
        "mean_us": round(statistics.fmean(merged), 2),
        "runs_p50_us": [round(percentile(run, 0.50), 2) for run in runs],
    }


def run_worker(backend: str, python: str, n: int, waits: int, nonce: str) -> dict:
    output = subprocess.run(
        [
            python,
            __file__,
            "--backend",
            backend,
            "--n",
            str(n),
            "--waits",
            str(waits),
            "--nonce",
            nonce,
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    if output.returncode != 0:
        raise SystemExit(f"{backend} worker failed:\n{output.stdout}\n{output.stderr}")
    return json.loads(output.stdout)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--backend", choices=("spike", "release"))
    parser.add_argument("--n", type=int, default=2000)
    parser.add_argument("--waits", type=int, default=200)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--nonce", default="r0")
    parser.add_argument("--python25", default=sys.executable)
    parser.add_argument("--python30", default=sys.executable)
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()

    if args.backend:
        print(
            json.dumps(
                asyncio.run(worker(args.backend, args.n, args.waits, args.nonce)),
                sort_keys=True,
            )
        )
        return 0

    records = []
    for round_number in range(args.rounds):
        order = ("release", "spike") if round_number % 2 == 0 else ("spike", "release")
        for backend in order:
            python = args.python25 if backend == "release" else args.python30
            record = run_worker(
                backend,
                python,
                args.n,
                args.waits,
                f"r{round_number}",
            )
            record.update({"engine": "installed-wheel", "round": round_number})
            records.append(record)

    merged = {}
    for case in CASES:
        release = [
            next(
                r["cases"][case]["p50_us"]
                for r in records
                if r["backend"] == "release" and r["round"] == round_number
            )
            for round_number in range(args.rounds)
        ]
        spike = [
            next(
                r["cases"][case]["p50_us"]
                for r in records
                if r["backend"] == "spike" and r["round"] == round_number
            )
            for round_number in range(args.rounds)
        ]
        release_p50 = statistics.median(release)
        spike_p50 = statistics.median(spike)
        merged[case] = {
            "release_p50_us": release_p50,
            "spike_p50_us": spike_p50,
            "ratio": round(spike_p50 / release_p50, 2),
        }
    records.append(
        {
            "engine": "installed-wheel",
            "kind": "summary",
            "n": args.n,
            "waits": args.waits,
            "rounds": args.rounds,
            "cases": merged,
        }
    )

    lines = "\n".join(json.dumps(record, sort_keys=True) for record in records)
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(lines + "\n")
    print(lines)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
