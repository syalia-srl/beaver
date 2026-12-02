"""Run the cold-path benchmark on a parent and a head wheel, alternately.

Every side runs in its own installed environment. The rounds alternate the
starting side so a slow drift in the shared host does not favor one side. The
summary records the SHA-256 of both wheels, of the fixed 256 KiB payload and of
every JSONL run, and fails if the two sides did not measure the same workload.
"""

import argparse
import hashlib
import json
import statistics
import subprocess
import sys
import tempfile
from pathlib import Path


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def run_side(args, side, round_number, root):
    python = getattr(args, f"{side}_python")
    wheel = getattr(args, f"{side}_wheel")
    output = root / f"{side}-{round_number}.jsonl"
    database = root / f"{side}-{round_number}.db"
    command = [
        python,
        str(args.script),
        "--package",
        "beaver_spike",
        "--artifact",
        str(wheel),
        "--label",
        side,
        "--commit",
        getattr(args, f"{side}_commit"),
        "--database",
        str(database),
        "--out",
        str(output),
        "--bytes",
        str(args.bytes),
        "--iterations",
        str(args.iterations),
    ]
    result = subprocess.run(command, capture_output=True, text=True)
    if result.returncode != 0:
        raise SystemExit(
            f"{side} round {round_number} failed:\n{result.stdout}\n{result.stderr}"
        )
    rows = [json.loads(line) for line in output.read_text().splitlines() if line]
    return {
        "side": side,
        "round": round_number,
        "file": output.name,
        "file_sha256": digest(output),
        "rows": rows,
        "stderr": result.stderr.strip(),
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--head-python", required=True)
    parser.add_argument("--head-wheel", required=True)
    parser.add_argument("--parent-python", required=True)
    parser.add_argument("--parent-wheel", required=True)
    parser.add_argument("--head-commit", required=True)
    parser.add_argument("--parent-commit", required=True)
    parser.add_argument("--script", required=True)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--iterations", type=int, default=100)
    parser.add_argument("--bytes", type=int, default=256 * 1024)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()

    runs = []
    with tempfile.TemporaryDirectory(prefix="beaver-cold-") as directory:
        root = Path(directory)
        for round_number in range(1, args.rounds + 1):
            order = ("head", "parent") if round_number % 2 else ("parent", "head")
            for side in order:
                runs.append(run_side(args, side, round_number, root))

    provenance = {}
    cases = {}
    for run in runs:
        for row in run["rows"]:
            if row["case"] == "provenance":
                provenance.setdefault(run["side"], row)
            else:
                cases.setdefault(row["case"], {}).setdefault(run["side"], []).append(
                    row
                )

    head_provenance = provenance["head"]
    parent_provenance = provenance["parent"]
    for key in ("bytes", "payload_sha256", "iterations"):
        if head_provenance[key] != parent_provenance[key]:
            raise SystemExit(f"workload mismatch in {key}")
    if head_provenance["artifact_sha256"] != digest(args.head_wheel):
        raise SystemExit("head wheel hash does not match the measured provenance")
    if parent_provenance["artifact_sha256"] != digest(args.parent_wheel):
        raise SystemExit("parent wheel hash does not match the measured provenance")

    summary = {
        "bytes": args.bytes,
        "iterations": args.iterations,
        "rounds": args.rounds,
        "head": {
            "commit": head_provenance["commit"],
            "artifact_sha256": head_provenance["artifact_sha256"],
            "artifact": head_provenance["artifact"],
        },
        "parent": {
            "commit": parent_provenance["commit"],
            "artifact_sha256": parent_provenance["artifact_sha256"],
            "artifact": parent_provenance["artifact"],
        },
        "payload_sha256": head_provenance["payload_sha256"],
        "runs": [
            {
                "side": run["side"],
                "round": run["round"],
                "file": run["file"],
                "file_sha256": run["file_sha256"],
            }
            for run in runs
        ],
        "cases": {},
    }
    for case, sides in cases.items():
        if set(sides) != {"head", "parent"}:
            raise SystemExit(f"case {case} is missing a side")
        entry = {}
        for side in ("parent", "head"):
            rates = [row["per_second"] for row in sides[side]]
            entry[side] = {
                "median_per_second": statistics.median(rates),
                "runs": len(rates),
                "file_sha256": [
                    run["file_sha256"]
                    for run in runs
                    if run["side"] == side
                    and any(r["case"] == case for r in run["rows"])
                ],
            }
        entry["head_over_parent"] = (
            entry["head"]["median_per_second"] / entry["parent"]["median_per_second"]
        )
        summary["cases"][case] = entry

    Path(args.out).write_text(json.dumps(summary, indent=2) + "\n")
    for case, entry in summary["cases"].items():
        print(
            f"{case}: parent {entry['parent']['median_per_second']:.1f}/s,"
            f" head {entry['head']['median_per_second']:.1f}/s,"
            f" ratio {entry['head_over_parent']:.3f}"
        )
    print(f"head {summary['head']['artifact_sha256']}")
    print(f"parent {summary['parent']['artifact_sha256']}")
    print(f"payload {summary['payload_sha256']}")


if __name__ == "__main__":
    sys.exit(main())
