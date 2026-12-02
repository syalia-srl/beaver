"""Collect the public run and job identities the page cites into one file.

The cargo, wheel, coverage and fault lanes run as separate jobs. This reads the
artifacts they upload and writes the stable mapping the page and its checker
use, so a cited number can be traced to a run id and a job id instead of prose.

It also records the test selection and environment scope of every lane. The
wheel lane installs ``beaver-db==2.5.0`` for the differential children; the
fault lane is a clean wheel environment; the evidence lane installs 2.5 and
points ``REFERENCE_PYTHON`` at its own wheel interpreter. The counts are read
from the lane logs, never restated from memory.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path


def matches(directory: Path, pattern: str) -> list[Path]:
    return sorted(directory.glob(pattern))


def first(directory: Path, pattern: str) -> Path:
    found = matches(directory, pattern)
    if not found:
        raise SystemExit(f"no {pattern} under {directory}")
    return found[0]


def optional(directory: Path, pattern: str) -> Path | None:
    found = matches(directory, pattern)
    return found[0] if found else None


def key_values(path: Path) -> dict[str, str]:
    found = {}
    for line in path.read_text().splitlines():
        if line.startswith("  "):
            continue
        if "=" in line:
            key, value = line.split("=", 1)
            found.setdefault(key.strip(), value.strip())
        elif ": " in line:
            key, value = line.split(": ", 1)
            found.setdefault(key.strip(), value.strip())
    return found


def counts(path: Path) -> tuple[int, int]:
    text = path.read_text()
    passed = re.search(r"(\d+) passed", text)
    if not passed:
        raise SystemExit(f"{path} has no passed count")
    skipped = re.search(r"(\d+) skipped", text)
    return int(passed.group(1)), int(skipped.group(1)) if skipped else 0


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
    evidence_dirs = matches(root, "contract-evidence-*/**/run_identity.txt")
    evidence_identity = evidence_dirs[0] if evidence_dirs else None
    rust_artifact = optional(root, "rust-suites-*")
    wheel_artifact = first(root, "wheel-provenance-*")
    wheel_evidence = first(root, "wheel-evidence-*")
    coverage_artifact = first(root, "core-coverage-*")
    fault_artifact = first(root, "migrate-faults-*")
    payload_artifact = optional(root, "wheel-payload-*")

    wheel = key_values(wheel_artifact / "wheel_provenance.txt")
    if rust_artifact is not None:
        rust = key_values(rust_artifact / "cargo_identity.txt")
    elif evidence_identity is not None:
        rust = key_values(evidence_identity)
    else:
        raise SystemExit("no rust lane identity or contract evidence identity")
    coverage = key_values(
        coverage_artifact / "coverage/channel_coverage.txt"
    )
    fault = key_values(fault_artifact / "fault_provenance.txt")
    evidence = key_values(evidence_identity) if evidence_identity else {}

    heads = {
        "wheel": wheel.get("head"),
        "fault": fault.get("head"),
    }
    if evidence:
        heads["evidence"] = evidence.get("head")
    if len(set(heads.values())) != 1:
        raise SystemExit(f"lane artifacts name different sources: {heads}")

    if not evidence_identity:
        raise SystemExit("no contract-evidence artifact with run_identity.txt")

    wheel_selected, wheel_selected_skipped = counts(wheel_evidence / "pytest30.txt")
    wheel_full, wheel_full_skipped = counts(wheel_evidence / "pytest30_full.txt")
    evidence_selected, evidence_selected_skipped = counts(
        evidence_identity.parent / "pytest30.txt"
    )
    evidence_full, evidence_full_skipped = counts(
        evidence_identity.parent / "pytest30_full.txt"
    )
    fault_passed, fault_skipped = counts(fault_artifact / "faults.txt")
    clean_path = fault_artifact / "clean_wheel.txt"
    clean_selected, clean_selected_skipped = (
        counts(clean_path) if clean_path.is_file() else (0, 0)
    )

    comparison_path = (
        payload_artifact / "wheel_payload_comparison.txt"
        if payload_artifact is not None
        else None
    )
    if comparison_path is None or not comparison_path.is_file():
        raise SystemExit("no wheel-payload artifact with a comparison")
    comparison = key_values(comparison_path)
    if comparison.get("left sha256") != wheel.get("sha256"):
        raise SystemExit("payload comparison left wheel is not the wheel-lane wheel")
    if comparison.get("right sha256") != fault.get("sha256"):
        raise SystemExit("payload comparison right wheel is not the fault-lane wheel")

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
        f"evidence_run={evidence['run']}",
        f"evidence_job={evidence['job']}",
        f"fault_run={fault['run']}",
        f"fault_job={fault['job']}",
        f"wheel_name={wheel['wheel']}",
        f"wheel_sha256={wheel['sha256']}",
        f"wheel_selected_passed={wheel_selected}",
        f"wheel_selected_skipped={wheel_selected_skipped}",
        f"wheel_full_passed={wheel_full}",
        f"wheel_full_skipped={wheel_full_skipped}",
        # Kept for the page builder, which calls the wheel lane's selection
        # "wheel" and its full run "full".
        f"wheel_passed={wheel_selected}",
        f"evidence_selected_passed={evidence_selected}",
        f"evidence_selected_skipped={evidence_selected_skipped}",
        f"evidence_full_passed={evidence_full}",
        f"evidence_full_skipped={evidence_full_skipped}",
        f"fault_passed={fault_passed}",
        f"fault_skipped={fault_skipped}",
        f"clean_wheel_selected_passed={clean_selected}",
        f"clean_wheel_selected_skipped={clean_selected_skipped}",
        f"clean_wheel_sha256={fault['sha256']}",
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
