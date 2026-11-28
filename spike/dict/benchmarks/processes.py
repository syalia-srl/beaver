"""Benchmark installed clients against one local SQLite file per trial."""

import argparse
import asyncio
import collections
import json
import math
import multiprocessing as mp
import sqlite3
import tempfile
import time
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

from beaver_spike import AsyncBeaverDB

TABLE = "__beaver_dicts__"
SELECT = f"SELECT value FROM {TABLE} WHERE dict_name='bench' AND key=?"
UPSERT = f"INSERT OR REPLACE INTO {TABLE} (dict_name,key,value,expires_at) VALUES ('bench',?,?,NULL)"


async def run_worker(path, backend, role, index, operations, batch_size, gate, timeout):
    if backend == "beaver":
        db = AsyncBeaverDB(path, connection_timeout=timeout)
        await db.connect()
        d = db.dict("bench")
    else:
        conn = sqlite3.connect(path, timeout=timeout, isolation_level=None)
    # Process start, imports, connection setup and schema discovery precede the barrier.
    gate.wait(timeout=90)
    elapsed = []
    failures = collections.Counter()
    rejected = set()
    started = time.monotonic_ns()
    for i in range(operations):
        key = f"w{index}-{i}"
        start = time.perf_counter_ns()
        try:
            if backend == "beaver":
                if role == "reader":
                    assert await d.get("sentinel") == {"alive": True}
                elif role == "counter":
                    async with db.transaction():
                        await d.set("counter", await d.get("counter") + 1)
                elif role == "batch":
                    async with d.batched() as batch:
                        for j in range(batch_size):
                            batch.set(f"{key}-{j}", i)
                else:
                    await d.set(key, i)
            elif role == "reader":
                assert json.loads(
                    conn.execute(SELECT, ("sentinel",)).fetchone()[0]
                ) == {"alive": True}
            elif role == "counter":
                conn.execute("BEGIN IMMEDIATE")
                old = json.loads(conn.execute(SELECT, ("counter",)).fetchone()[0])
                conn.execute(UPSERT, ("counter", json.dumps(old + 1)))
                conn.commit()
            elif role == "batch":
                conn.execute("BEGIN IMMEDIATE")
                conn.executemany(
                    UPSERT, ((f"{key}-{j}", json.dumps(i)) for j in range(batch_size))
                )
                conn.commit()
            else:
                conn.execute(UPSERT, (key, json.dumps(i)))
            elapsed.append((time.perf_counter_ns() - start) / 1e6)
        except AssertionError:
            raise
        except Exception as exc:
            failures[type(exc).__name__] += 1
            rejected.add(i)
            if backend == "sqlite" and conn.in_transaction:
                conn.rollback()
    finished = time.monotonic_ns()
    if backend == "beaver":
        await db.close()
    else:
        conn.close()
    return role, started, finished, elapsed, failures, rejected


def worker(*args):
    return asyncio.run(run_worker(*args))


async def initialize(path, timeout):
    async with AsyncBeaverDB(path, connection_timeout=timeout) as db:
        d = db.dict("bench")
        await d.set("counter", 0)
        await d.set("sentinel", {"alive": True})


def percentile(values, fraction):
    return (
        round(sorted(values)[math.ceil(fraction * len(values)) - 1], 3)
        if values
        else None
    )


def trial(
    directory,
    backend,
    label,
    writers,
    readers,
    operations,
    batch_size,
    journal,
    timeout,
):
    with tempfile.TemporaryDirectory(dir=directory) as tmp:
        path = str(Path(tmp) / "trial.db")
        asyncio.run(initialize(path, timeout))
        with sqlite3.connect(path) as conn:
            if journal != "default":
                conn.execute(f"PRAGMA journal_mode={journal}").fetchone()
            effective = conn.execute("PRAGMA journal_mode").fetchone()[0]
        roles = [label] * writers + ["reader"] * readers
        context = mp.get_context("spawn")
        with (
            context.Manager() as manager,
            ProcessPoolExecutor(len(roles), mp_context=context) as pool,
        ):
            gate = manager.Barrier(len(roles))
            futures = [
                pool.submit(
                    worker,
                    path,
                    backend,
                    role,
                    index,
                    operations,
                    batch_size,
                    gate,
                    timeout,
                )
                for index, role in enumerate(roles)
            ]
            results = [future.result(timeout=180) for future in futures]
        seconds = (max(r[2] for r in results) - min(r[1] for r in results)) / 1e9
        errors = sum((r[4] for r in results), collections.Counter())
        ok_by_role = {
            role: sum(len(r[3]) for r in results if r[0] == role) for role in set(roles)
        }
        tx_ok = sum(ok_by_role.values())
        rows_per_write = batch_size if label == "batch" else 1
        verified_writes = ok_by_role.get(label, 0) * rows_per_write if writers else 0
        # Verify all acknowledged mutations and reject malformed or unexpected committed rows.
        with sqlite3.connect(path) as conn:
            rows = dict(
                conn.execute(f"SELECT key,value FROM {TABLE} WHERE dict_name='bench'")
            )
            assert json.loads(rows.pop("sentinel")) == {"alive": True}
            assert json.loads(rows.pop("counter")) == (
                verified_writes if label == "counter" else 0
            )
            assert len(rows) == (0 if label == "counter" else verified_writes)
            if label in ("write", "batch"):
                acknowledged_keys = {
                    f"w{owner}-{i}{suffix}"
                    for owner in range(writers)
                    for i in range(operations)
                    if i not in results[owner][5]
                    for suffix in (
                        [f"-{j}" for j in range(batch_size)]
                        if label == "batch"
                        else [""]
                    )
                }
                assert set(rows) == acknowledged_keys
            for key, raw in rows.items():
                owner, ordinal, *suffix = key.split("-")
                assert 0 <= int(owner[1:]) < writers and 0 <= int(ordinal) < operations
                assert (
                    not suffix if label != "batch" else 0 <= int(suffix[0]) < batch_size
                )
                assert json.loads(raw) == int(ordinal)
            assert conn.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        return dict(
            operations_per_worker=operations,
            batch_size=batch_size,
            timeout_s=timeout,
            backend=backend,
            workload=label,
            writers=writers,
            readers=readers,
            journal=effective,
            seconds=round(seconds, 4),
            acknowledged=tx_ok,
            failures=dict(errors),
            verified_writes=verified_writes,
            operations_s=round(tx_ok / seconds),
            writes_s=round(verified_writes / seconds),
            latency_ms={
                role: {
                    "p50": percentile(v, 0.5),
                    "p95": percentile(v, 0.95),
                    "p99": percentile(v, 0.99),
                    "max": round(max(v), 3) if v else None,
                }
                for role in set(roles)
                if (v := [t for r in results if r[0] == role for t in r[3]])
            },
        )


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("directory", type=Path, help="Filesystem used for database files")
    p.add_argument("--operations", type=int, default=120)
    p.add_argument("--repeats", type=int, default=3)
    p.add_argument("--timeout", type=float, default=30)
    p.add_argument("--journal", choices=["wal", "delete", "default"], default="default")
    p.add_argument("--batch-size", type=int, default=32)
    p.add_argument(
        "--backends",
        nargs="+",
        choices=["beaver", "sqlite"],
        default=["sqlite", "beaver"],
    )
    p.add_argument("--mixed-only", action="store_true")
    args = p.parse_args()
    scenarios = [
        ("write", 1, 0),
        ("reader", 0, 1),
        ("write", 2, 0),
        ("write", 2, 2),
        ("counter", 4, 2),
        ("batch", 2, 2),
    ]
    failures = 0
    for repeat in range(args.repeats):
        for label, writers, readers in scenarios:
            if args.mixed_only and writers + readers < 2:
                continue
            for backend in args.backends[:: 1 if repeat % 2 == 0 else -1]:
                result = trial(
                    args.directory,
                    backend,
                    label,
                    writers,
                    readers,
                    args.operations,
                    args.batch_size,
                    args.journal,
                    args.timeout,
                )
                failures += sum(result["failures"].values())
                print(json.dumps(dict(repeat=repeat + 1, **result)), flush=True)
    if failures:
        raise SystemExit(f"{failures} operations failed")


if __name__ == "__main__":
    main()
