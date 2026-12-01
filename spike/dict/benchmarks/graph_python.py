"""Compare the installed 3.0 graph wheel with released Beaver 2.5.

The same edges, in the same insertion order, are measured through both
installed wheels. Every trial owns its process and its database file; the
driver alternates the backend order between rounds, warms each case before
timing it, and reports p50 and p95 over repeated runs. The native figures come
from ``examples/graph_bench.rs`` and are labelled ``engine=native`` in
``results/graph-native-*.jsonl``; the numbers here are the whole installed call
path, not the engine.

    python benchmarks/graph_python.py --python25 /path/to/beaver-2.5/bin/python \
        --python30 /path/to/beaver-3.0/bin/python --out benchmarks/results/graph-python.jsonl

Each backend can also be run alone, which is how the driver calls itself:

    python benchmarks/graph_python.py --backend spike
"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

CASES = ("link", "children", "parents", "edges", "get")


def percentile(values: list[float], fraction: float) -> float:
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(len(ordered) * fraction))]


async def worker(backend: str, n: int, queries: int, repeats: int, nonce: str) -> dict:
    if backend == "spike":
        from beaver_spike import AsyncBeaverDB
    else:
        from beaver import AsyncBeaverDB

    directory = Path(tempfile.mkdtemp(dir=os.environ.get("BEAVER_BENCH_DIR") or None))
    path = directory / f"{backend}-{nonce}.db"
    try:
        async with AsyncBeaverDB(path) as db:
            graph = db.graph("bench")
            for index in range(n):
                await graph.link(f"s{index % 1_000}", f"t{index}", "L", {"i": index})
            assert await graph.count() == n

            async def children(index: int) -> None:
                async for _ in graph.children(f"s{index % 1_000}"):
                    pass

            async def parents(index: int) -> None:
                async for _ in graph.parents(f"t{index % n}"):
                    pass

            async def edges(index: int) -> None:
                async for _ in graph.edges(f"s{index % 1_000}", "L"):
                    pass

            async def get(index: int) -> None:
                await graph.get(f"s{index % 1_000}", f"t{index % n}", "L")

            async def link(index: int) -> None:
                await graph.link(
                    f"s{index % 1_000}", f"t{index % n}", "L", {"i": index}
                )

            functions = {
                "link": (link, n),
                "children": (children, queries),
                "parents": (parents, queries),
                "edges": (edges, queries),
                "get": (get, queries),
            }
            cases = {}
            for name in CASES:
                function, count = functions[name]
                for index in range(min(count, 200)):
                    await function(index)
                runs = []
                for _ in range(repeats):
                    latencies = []
                    for index in range(count):
                        started = time.perf_counter_ns()
                        await function(index)
                        latencies.append((time.perf_counter_ns() - started) / 1000.0)
                    runs.append(latencies)
                merged = [value for run in runs for value in run]
                cases[name] = {
                    "n": len(merged),
                    "p50_us": round(percentile(merged, 0.50), 2),
                    "p95_us": round(percentile(merged, 0.95), 2),
                    "mean_us": round(statistics.fmean(merged), 2),
                    "runs_p50_us": [round(percentile(run, 0.50), 2) for run in runs],
                }
        return {
            "backend": backend,
            "nonce": nonce,
            "n": n,
            "queries": queries,
            "repeats": repeats,
            "cases": cases,
        }
    finally:
        path.unlink(missing_ok=True)
        directory.rmdir()


def run_worker(
    backend: str, python: str, n: int, queries: int, repeats: int, nonce: str
) -> dict:
    output = subprocess.run(
        [
            python,
            __file__,
            "--backend",
            backend,
            "--n",
            str(n),
            "--queries",
            str(queries),
            "--repeats",
            str(repeats),
            "--nonce",
            nonce,
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    return json.loads(output.stdout.strip().splitlines()[-1])


def compare(args: argparse.Namespace) -> int:
    backends = {
        "release": args.python25,
        "spike": args.python30,
    }
    trials = []
    for round_number in range(args.rounds):
        order = ["release", "spike"]
        if round_number % 2:
            order.reverse()
        for backend in order:
            trial = run_worker(
                backend,
                backends[backend],
                args.n,
                args.queries,
                args.repeats,
                f"r{round_number}",
            )
            trial["round"] = round_number
            trial["engine"] = "installed-wheel"
            trials.append(trial)

    lines = [json.dumps(trial, sort_keys=True) for trial in trials]
    summary = {}
    for case in CASES:
        release = [
            trial["cases"][case]["p50_us"]
            for trial in trials
            if trial["backend"] == "release"
        ]
        spike = [
            trial["cases"][case]["p50_us"]
            for trial in trials
            if trial["backend"] == "spike"
        ]
        summary[case] = {
            "release_p50_us": round(statistics.median(release), 2),
            "spike_p50_us": round(statistics.median(spike), 2),
            "ratio": round(statistics.median(spike) / statistics.median(release), 2),
        }
    record = {
        "kind": "summary",
        "engine": "installed-wheel",
        "n": args.n,
        "queries": args.queries,
        "rounds": args.rounds,
        "repeats": args.repeats,
        "cases": summary,
    }
    lines.append(json.dumps(record, sort_keys=True))
    text = "\n".join(lines) + "\n"
    if args.out:
        args.out.write_text(text)
    else:
        sys.stdout.write(text)
    print(json.dumps(record, sort_keys=True))
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--backend", choices=("release", "spike"))
    parser.add_argument("--python25")
    parser.add_argument("--python30")
    parser.add_argument("--n", type=int, default=2_000)
    parser.add_argument("--queries", type=int, default=5_000)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--nonce", default="trial")
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    if args.backend:
        print(
            json.dumps(
                asyncio.run(
                    worker(args.backend, args.n, args.queries, args.repeats, args.nonce)
                )
            )
        )
        return 0
    if not (args.python25 and args.python30):
        parser.error("give --python25 and --python30, or a single --backend")
    return compare(args)


if __name__ == "__main__":
    sys.exit(main())
