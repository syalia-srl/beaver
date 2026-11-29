"""Compare the Rust-core wheel with released Beaver 2.5, one workload per modality.

Every trial owns its process and its database file. The driver alternates the
backend order between rounds and starts the timer after the database is open,
so only library calls are timed. Reads run against a prefilled collection; the
prefill is not part of the measurement. Each trial verifies the stored state
before it reports, and no call is retried.

The four backends separate the engine from the commit durability. ``spike`` and
``release-normal`` commit at WAL's NORMAL level, which is the default on both
sides; ``spike-full`` and ``release-full`` opt in to FULL synchronous commits.
All four run in WAL.
"""

from __future__ import annotations

import argparse
import asyncio
import json
import statistics
import subprocess
import sys
import time
from pathlib import Path

MODALITIES = ("dict", "list", "queue", "log", "blob", "docs")
BACKENDS = ("spike", "spike-full", "release-full", "release-normal")
READ_LIMIT = 100


def value(index: int) -> dict:
    return {"i": index, "text": "café", "flag": True}


def payload(index: int) -> bytes:
    """One kilobyte of binary data, distinct per key."""
    return f"blob-{index}-".encode() + bytes(range(64)) * 16


def document(index: int) -> dict:
    """A small document with enough text for the full-text index."""
    return {
        "title": f"document {index}",
        "text": "alpha beta gamma delta epsilon",
        "meta": {"n": index, "tag": "bench"},
    }


def open_database(backend: str, path: Path):
    if backend.startswith("spike"):
        from beaver_spike import AsyncBeaverDB

        return AsyncBeaverDB(str(path), pragma_synchronous=backend == "spike-full")
    from beaver import AsyncBeaverDB

    return AsyncBeaverDB(str(path), pragma_synchronous=backend == "release-full")


async def prefill(manager, modality: str, count: int) -> None:
    for index in range(count):
        if modality == "dict":
            await manager.set(f"k{index}", value(index))
        elif modality == "list":
            await manager.push(value(index))
        elif modality == "queue":
            await manager.put(value(index), float(index % 5))
        elif modality == "blob":
            await manager.put(f"k{index}", payload(index), {"i": index})
        elif modality == "docs":
            await manager.index(id=f"k{index}", body=document(index))
        else:
            await manager.log(value(index))


async def verify(manager, modality: str, op: str, count: int) -> bool:
    if op == "write":
        if modality == "dict":
            return await manager.get("w0") == value(0)
        if modality == "blob":
            return await manager.get("w0") == payload(0)
        if modality == "docs":
            return (await manager.get("w0")).body == document(0)
        if modality == "queue":
            return await manager.count() == count
        return await manager.count() == count
    if modality == "dict":
        return await manager.get("k0") == value(0)
    if modality == "blob":
        return await manager.count() == count
    if modality == "docs":
        return await manager.count() == count and (
            await manager.get("k0")
        ).body == document(0)
    if modality == "queue":
        return await manager.count() == 0
    return await manager.count() == count


async def trial(
    backend: str, modality: str, op: str, count: int, directory: Path
) -> dict:
    path = directory / f"{backend}-{modality}-{op}-{time.time_ns()}.db"
    latencies: list[float] = []
    errors = 0
    try:
        async with open_database(backend, path) as db:
            manager = getattr(db, modality)("bench")
            if op == "read":
                await prefill(manager, modality, count)

            started = time.perf_counter()
            for index in range(count):
                before = time.perf_counter()
                try:
                    if modality == "dict":
                        if op == "write":
                            await manager.set(f"w{index}", value(index))
                        else:
                            await manager.get(f"k{index % count}")
                    elif modality == "list":
                        if op == "write":
                            await manager.push(value(index))
                        else:
                            await manager.get(index % count)
                    elif modality == "queue":
                        if op == "write":
                            await manager.put(value(index), float(index % 5))
                        else:
                            await manager.get(block=False)
                    elif modality == "blob":
                        if op == "write":
                            await manager.put(f"w{index}", payload(index), {"i": index})
                        else:
                            await manager.get(f"k{index % count}")
                    elif modality == "docs":
                        if op == "write":
                            await manager.index(id=f"w{index}", body=document(index))
                        else:
                            await manager.get(f"k{index % count}")
                    else:
                        if op == "write":
                            await manager.log(value(index))
                        else:
                            await manager.range(None, None, READ_LIMIT, None, "DESC")
                except Exception:
                    errors += 1
                latencies.append(time.perf_counter() - before)
            elapsed = time.perf_counter() - started

            verified = await verify(manager, modality, op, count)
    finally:
        path.unlink(missing_ok=True)

    latencies.sort()
    return {
        "backend": backend,
        "modality": modality,
        "op": op,
        "ops": count,
        "ops_s": count / elapsed if elapsed else 0.0,
        "p50_us": statistics.median(latencies) * 1e6,
        "p95_us": latencies[min(len(latencies) - 1, int(len(latencies) * 0.95))] * 1e6,
        "errors": errors,
        "verified": verified,
    }


async def run_backend(
    backend: str, count: int, rounds: int, directory: Path, modalities=MODALITIES
) -> list[dict]:
    records = []
    for round_index in range(rounds):
        for modality in modalities:
            for op in ("write", "read"):
                record = await trial(backend, modality, op, count, directory)
                record["round"] = round_index + 1
                print(json.dumps(record, ensure_ascii=False), flush=True)
                records.append(record)
    return records


def drive(args: argparse.Namespace) -> int:
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with args.out.open("w", encoding="utf-8") as sink:
        for round_index in range(args.rounds):
            order = BACKENDS if round_index % 2 == 0 else tuple(reversed(BACKENDS))
            for backend in order:
                completed = subprocess.run(
                    [
                        sys.executable,
                        str(Path(__file__).resolve()),
                        "--backend",
                        backend,
                        "--operations",
                        str(args.operations),
                        "--rounds",
                        "1",
                        *(
                            flag
                            for modality in args.modalities
                            for flag in ("--modality", modality)
                        ),
                        str(args.data),
                    ],
                    capture_output=True,
                    text=True,
                )
                if completed.returncode != 0:
                    sys.stderr.write(completed.stderr)
                    return completed.returncode
                sink.write(completed.stdout)
    return 0


def summarize(path: Path) -> None:
    grouped: dict[tuple[str, str, str], list[dict]] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        record = json.loads(line)
        grouped.setdefault(
            (record["backend"], record["modality"], record["op"]), []
        ).append(record)

    header = f"{'modality':8} {'op':6} {'backend':15} {'ops/s':>10} {'p50 µs':>10} {'p95 µs':>10} {'errors':>7}"
    print(header)
    print("-" * len(header))
    for modality in MODALITIES:
        for op in ("write", "read"):
            for backend in BACKENDS:
                trials = grouped.get((backend, modality, op))
                if not trials:
                    continue
                ops_s = statistics.median(t["ops_s"] for t in trials)
                p50 = statistics.median(t["p50_us"] for t in trials)
                p95 = statistics.median(t["p95_us"] for t in trials)
                errors = sum(t["errors"] for t in trials)
                failed = sum(1 for t in trials if not t["verified"])
                print(
                    f"{modality:8} {op:6} {backend:15} {ops_s:10.0f} {p50:10.1f} "
                    f"{p95:10.1f} {errors:7d}"
                    + (f"  unverified={failed}" if failed else "")
                )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("data", type=Path, help="directory on the intended data volume")
    parser.add_argument("--operations", type=int, default=200)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--out", type=Path, default=Path("trials.jsonl"))
    parser.add_argument("--backend", choices=BACKENDS, help=argparse.SUPPRESS)
    parser.add_argument(
        "--modality",
        action="append",
        choices=MODALITIES,
        dest="modalities",
        help="repeat to run a subset; default is every modality",
    )
    args = parser.parse_args()
    args.modalities = args.modalities or list(MODALITIES)
    args.data.mkdir(parents=True, exist_ok=True)
    if args.backend:
        asyncio.run(
            run_backend(
                args.backend, args.operations, args.rounds, args.data, args.modalities
            )
        )
        return 0
    status = drive(args)
    if status == 0:
        summarize(args.out)
    return status


if __name__ == "__main__":
    raise SystemExit(main())
