"""Measure native raw SQL and its row spool from the native coverage lane."""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path

SOURCES = ("src/sql.rs", "src/sql/spool.rs")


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
    sources = {Path(source).resolve(): source for source in SOURCES}
    command.extend(str(path) for path in sources)
    result = subprocess.run(command, capture_output=True, text=True)
    if result.returncode != 0:
        raise SystemExit(result.stderr.strip() or result.stdout.strip())
    if result.stderr:
        raise SystemExit(result.stderr.strip())
    files = {
        sources[path]: file["summary"]
        for mapping in json.loads(result.stdout)["data"]
        for file in mapping["files"]
        if (path := Path(file["filename"]).resolve()) in sources
    }
    if files.keys() != set(SOURCES):
        raise SystemExit(f"expected SQL mappings for {SOURCES}, found {list(files)}")
    report = {}
    for source, summary in files.items():
        sub = {
            kind: {key: summary[kind][key] for key in ("covered", "count")}
            for kind in ("lines", "branches")
        }
        lines, branches = sub["lines"], sub["branches"]
        if not lines["count"] or not lines["covered"] or not branches["count"]:
            raise SystemExit(
                f"native SQL profile has no measurable coverage for {source}"
            )
        print(
            f"Total {source}: lines {lines['covered']}/{lines['count']}, "
            f"branches {branches['covered']}/{branches['count']}"
        )
        report[source] = sub
    # Keep the existing top-level counters for sql.rs.
    lines, branches = report[SOURCES[0]]["lines"], report[SOURCES[0]]["branches"]
    if args.json is not None:
        args.json.write_text(
            json.dumps({"lines": lines, "branches": branches, "files": report})
        )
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
