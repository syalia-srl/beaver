"""Measure a native-only module from the native coverage lane."""

from __future__ import annotations

import argparse
import hashlib
import json
import subprocess
import sys
from pathlib import Path


def objects(artifacts: Path) -> list[str]:
    found = []
    for line in artifacts.read_text().splitlines():
        record = json.loads(line)
        if (
            record.get("reason") == "compiler-artifact"
            and record.get("profile", {}).get("test")
            and record.get("executable")
        ):
            found.append(record["executable"])
    if not found:
        raise SystemExit("no linked test objects in the native lane")
    return found


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("native", type=Path, help="the native lane directory")
    parser.add_argument("--llvm-cov", required=True)
    parser.add_argument("--source", choices=("migrate", "backup"), default="migrate")
    parser.add_argument("--total-lines", type=int)
    parser.add_argument("--total-branches", type=int)
    parser.add_argument("--expect-lines", type=int, default=None)
    parser.add_argument("--expect-branches", type=int, default=None)
    parser.add_argument("--json", type=Path, default=None)
    args = parser.parse_args()

    profile = args.native / "native.profdata"
    artifacts = args.native / "native-artifacts.jsonl"
    if not profile.is_file():
        raise SystemExit(f"missing profile {profile}")
    first, *rest = objects(artifacts)
    command = [
        args.llvm_cov,
        "export",
        "-num-threads=1",
        "-skip-functions",
        first,
        f"-instr-profile={profile}",
    ]
    for obj in rest:
        command.extend(["-object", obj])
    source = Path("src") / f"{args.source}.rs"
    command.append(str(source.resolve()))
    result = subprocess.run(command, capture_output=True, text=True)
    if result.returncode != 0:
        raise SystemExit(result.stderr.strip() or result.stdout.strip())
    if result.stderr:
        raise SystemExit(result.stderr.strip())
    data = json.loads(result.stdout)["data"]
    totals = data[0]["totals"]
    lines = totals["lines"]
    branches = totals["branches"]
    print(
        f"Total {source}: lines {lines['covered']}/{lines['count']}, "
        f"branches {branches['covered']}/{branches['count']}"
    )
    if args.json is not None:
        args.json.write_text(
            json.dumps(
                {
                    "source_sha256": hashlib.sha256(source.read_bytes()).hexdigest(),
                    "lines": {
                        "covered": lines["covered"],
                        "count": lines["count"],
                    },
                    "branches": {
                        "covered": branches["covered"],
                        "count": branches["count"],
                    },
                }
            )
        )
    if args.total_lines is not None and lines["count"] != args.total_lines:
        print(
            f"expected {args.total_lines} total lines, found {lines['count']}",
            file=sys.stderr,
        )
        return 1
    if args.total_branches is not None and branches["count"] != args.total_branches:
        print(
            f"expected {args.total_branches} total branches, found {branches['count']}",
            file=sys.stderr,
        )
        return 1
    if args.expect_lines is not None and lines["covered"] != args.expect_lines:
        print(
            f"expected {args.expect_lines} covered lines, found {lines['covered']}",
            file=sys.stderr,
        )
        return 1
    if args.expect_branches is not None and branches["covered"] != args.expect_branches:
        print(
            f"expected {args.expect_branches} covered branches, found {branches['covered']}",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
