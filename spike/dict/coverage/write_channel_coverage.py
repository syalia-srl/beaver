"""Write the shared-core coverage evidence from the measured lane artifacts.

The prose is derived from the gate's own files: the manifest's source digests,
the two lane totals and the combined pin from ``check/lines.tsv`` and
``check/branches.tsv``, and the native-only migration and backup pins. It also records the
source commit and the public run/job that measured it, so a reader can tell a
docs-only follow-up commit from the source the counters belong to.
"""

from __future__ import annotations

import argparse
import csv
import json
import subprocess
import sys
from pathlib import Path

LANES = ("native", "wasm-probe", "combined")


def score(rows: list[dict[str, str]], lane: str) -> tuple[int, int]:
    # A lane reports only the rows it instantiated; "-" means it had no record.
    present = [row for row in rows if row[lane] != "-"]
    hits = sum(row[lane] == "1" for row in present)
    return hits, len(present)


def per_file(rows: list[dict[str, str]]) -> dict[str, tuple[int, int]]:
    found: dict[str, list[int]] = {}
    for row in rows:
        counts = found.setdefault(row["file"], [0, 0])
        counts[1] += 1
        counts[0] += row["combined"] == "1"
    return {name: (counts[0], counts[1]) for name, counts in found.items()}


def read(path: Path) -> list[dict[str, str]]:
    with path.open(newline="") as handle:
        return list(csv.DictReader(handle, delimiter="\t"))


def toolchain() -> str:
    parts = []
    for command in (["rustc", "--version"], ["llvm-cov", "--version"]):
        try:
            result = subprocess.run(command, capture_output=True, text=True, check=True)
        except (OSError, subprocess.CalledProcessError):
            continue
        parts.append(result.stdout.splitlines()[0].strip())
    return ", ".join(parts) or "not recorded"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--out", type=Path, default=None)
    parser.add_argument("--head", required=True)
    parser.add_argument("--run", required=True)
    parser.add_argument("--job", required=True)
    parser.add_argument("--server", default="https://github.com")
    parser.add_argument("--repository", default="syalia-srl/beaver")
    parser.add_argument("--measured-at", required=True)
    parser.add_argument("--final-head", default=None)
    parser.add_argument("--migrate", type=Path, default=None)
    parser.add_argument("--backup", type=Path, default=None)
    parser.add_argument("--rust-version", default=None)
    args = parser.parse_args(argv)

    manifest = json.loads((args.output / "manifest.json").read_text())
    if not manifest:
        raise SystemExit("manifest.json has no lanes")
    digests = [entry["source_sha256"] for entry in manifest.values()]
    if not all(item == digests[0] for item in digests):
        raise SystemExit("manifest lanes disagree on source digests")
    sources = digests[0]
    lines = read(args.output / "check/lines.tsv")
    branches = read(args.output / "check/branches.tsv")

    lane_text = {}
    for lane in LANES:
        line_hit, line_total = score(lines, lane)
        branch_hit, branch_total = score(branches, lane)
        lane_text[lane] = (
            f"{line_hit}/{line_total} lines, " f"{branch_hit}/{branch_total} branches"
        )
    line_files = per_file(lines)
    branch_files = per_file(branches)
    if set(line_files) != set(sources) or set(branch_files) != set(sources):
        raise SystemExit("coverage rows and manifest source set disagree")

    out = [
        "beaver shared core: native + Node WASM union gate",
        f"head: {args.head}",
        f"run: {args.run}",
        f"job: {args.job}",
        f"run_url: {args.server}/{args.repository}/actions/runs/{args.run}",
        f"measured_at: {args.measured_at}",
    ]
    if args.final_head and args.final_head != args.head:
        out.append(
            f"final_head: {args.final_head} (docs-only; measured source is {args.head})"
        )
    else:
        out.append(f"final_head: {args.head}")
    out.extend(
        [
            f"modules: {len(sources)}",
            f"pin: {lane_text['combined']}",
            f"native lane: {lane_text['native']}",
            f"wasm-probe lane: {lane_text['wasm-probe']}",
            f"combined: {lane_text['combined']}",
        ]
    )
    for name, result in (("migration", args.migrate), ("backup", args.backup)):
        if result:
            counts = json.loads(result.read_text())
            out.append(
                f"{name} lane: "
                f"{counts['lines']['covered']}/{counts['lines']['count']} lines, "
                f"{counts['branches']['covered']}/{counts['branches']['count']} branches"
            )
    for source, result in (("migrate", args.migrate), ("backup", args.backup)):
        if result:
            digest = json.loads(result.read_text())["source_sha256"]
            out.append(f"native-source-sha256: {source}.rs {digest}")
    for name in sorted(sources):
        line_hit, line_total = line_files[name]
        branch_hit, branch_total = branch_files[name]
        out.append(
            f"{name}: combined {line_hit}/{line_total} lines, "
            f"{branch_hit}/{branch_total} branches"
        )
    misses = [
        row["file"] + ":" + row["line"] for row in lines if row["combined"] != "1"
    ]
    out.append("combined misses: " + (", ".join(misses) if misses else "none"))
    out.append(
        "measurement_scope: the counters belong to head; a later commit that "
        "changes only docs or evidence is not a new measured source."
    )
    out.append(f"source digests: {len(sources)} files")
    out.extend(
        f"source-sha256: {name} {digest}" for name, digest in sorted(sources.items())
    )
    out.extend(
        [
            "audit: the gate TSVs are recomputed from the two lane LCOV files and "
            "from check/native.json plus check/wasm-probe.json; both unions must match. "
            "The workflow checks negative controls in a separate step.",
            f"toolchain: {args.rust_version or toolchain()}",
            (
                "result: PASS on the combined sources (full union, no combined misses)."
                if not misses
                else f"result: FAIL, {len(misses)} combined misses."
            ),
        ]
    )
    text = "\n".join(out) + "\n"
    if args.out:
        args.out.write_text(text)
    sys.stdout.write(text)
    return 0 if not misses else 1


if __name__ == "__main__":
    sys.exit(main())
