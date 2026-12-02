"""Collect the public run and job identities the page cites into one file.

The cargo, wheel, coverage and fault lanes run as separate jobs. This reads the
artifacts they upload and writes the stable mapping the page and its checker
use, so a cited number can be traced to a run id and a job id instead of prose.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path


def first(directory: Path, pattern: str) -> Path:
    matches = sorted(directory.glob(pattern))
    if not matches:
        raise SystemExit(f"no {pattern} under {directory}")
    return matches[0]


def key_values(path: Path) -> dict[str, str]:
    found = {}
    for line in path.read_text().splitlines():
        if "=" in line:
            key, value = line.split("=", 1)
            found.setdefault(key.strip(), value.strip())
        elif ": " in line:
            key, value = line.split(": ", 1)
            found.setdefault(key.strip(), value.strip())
    return found


def passed(path: Path) -> int:
    match = re.search(r"(\d+) passed", path.read_text())
    if not match:
        raise SystemExit(f"{path} has no passed count")
    return int(match.group(1))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("artifacts", type=Path)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--red-rust-run", required=True)
    parser.add_argument("--red-rust-job", required=True)
    parser.add_argument("--red-wheel-run", required=True)
    parser.add_argument("--red-wheel-job", required=True)
    args = parser.parse_args(argv)

    root = args.artifacts
    evidence_identity = sorted(
        root.glob("contract-evidence-*/evidence/run_identity.txt")
    )
    rust = key_values(
        evidence_identity[0]
        if evidence_identity
        else first(root, "rust-suites-*") / "cargo_identity.txt"
    )
    wheel = key_values(first(root, "wheel-provenance-*") / "wheel_provenance.txt")
    coverage = key_values(
        first(root, "core-coverage-*") / "coverage/channel_coverage.txt"
    )
    wheel_evidence = first(root, "wheel-evidence-*")
    lines = [
        f"head={wheel['head']}",
        f"repository=syalia-srl/beaver",
        f"server=https://github.com",
        f"rust_run={rust['run']}",
        f"rust_job={rust['job']}",
        f"wheel_run={wheel['run']}",
        f"wheel_job={wheel['job']}",
        f"coverage_run={coverage['run']}",
        f"coverage_job={coverage['job']}",
        f"wheel_name={wheel['wheel']}",
        f"wheel_sha256={wheel['sha256']}",
        f"wheel_passed={passed(wheel_evidence / 'pytest30.txt')}",
        f"wheel_full_passed={passed(wheel_evidence / 'pytest30_full.txt')}",
        f"red_rust_run={args.red_rust_run}",
        f"red_rust_job={args.red_rust_job}",
        f"red_wheel_run={args.red_wheel_run}",
        f"red_wheel_job={args.red_wheel_job}",
    ]
    text = "\n".join(lines) + "\n"
    args.out.write_text(text)
    sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
