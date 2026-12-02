#!/usr/bin/env python3
"""Measure the archived-sketch count through installed 2.5 and the 3.0 wheel.

2.5 truncates the shared estimator (`int(E)`); the 3.0 core rounds it
(`estimate.round()`). The difference is at most one unit and only shows when
the estimate falls between two integers. This probe stores a fixed member set
in a 2.5 sketch, reads the count through both packages, and fails when the two
differ by more than that rounding floor. Its output is committed as evidence
and the difference stays a tracked compatibility item, not a behavior change.

Usage: probe_legacy_count.py --py25 PY25 --py30 PY30 --db PATH
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys

MEMBERS = 1000


async def run_25(path: str) -> dict[str, int]:
    import beaver

    db = await beaver.AsyncBeaverDB(path).connect()
    try:
        sketch = db.sketch("seen", capacity=MEMBERS, error_rate=0.01)
        for index in range(MEMBERS):
            await sketch.add(f"member-{index}")
        # count() is len(self._sketch) in 2.5, which truncates the estimate.
        counted = await sketch.count()
    finally:
        await db.close()
    return {"members": MEMBERS, "count": int(counted)}


async def run_30(path: str) -> dict[str, int]:
    from beaver_spike import AsyncBeaverDB

    async with AsyncBeaverDB(path, read_only=True) as db:
        counted = await db.sketch("seen").count()
    return {"members": MEMBERS, "count": int(counted)}


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--py25")
    parser.add_argument("--py30")
    parser.add_argument("--db")
    parser.add_argument("--impl", choices=("25", "30"))
    args = parser.parse_args()

    if args.impl:
        import asyncio

        result = asyncio.run(run_25(args.db) if args.impl == "25" else run_30(args.db))
        print(json.dumps(result))
        return 0

    if not (args.py25 and args.py30 and args.db):
        parser.error("need --py25, --py30 and --db, or --impl")

    def child(python: str, impl: str) -> dict[str, int]:
        out = subprocess.run(
            [python, __file__, "--impl", impl, "--db", args.db],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        return json.loads(out.strip().splitlines()[-1])

    reference = child(args.py25, "25")
    head = child(args.py30, "30")
    delta = head["count"] - reference["count"]
    print(f"beaver 2.5 members={reference['members']} count={reference['count']}")
    print(f"beaver 3.0 wheel read-only count={head['count']}")
    print(f"difference={delta:+d} (3.0 rounds the shared estimator, 2.5 truncates it)")
    if abs(delta) > 1:
        print(
            "the archived count drifted by more than one rounding unit", file=sys.stderr
        )
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
