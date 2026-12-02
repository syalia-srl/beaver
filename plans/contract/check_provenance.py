"""Check that the committed provenance files describe one measured source.

The page builder reads ``head_run_identity.txt`` and
``wheel_payload_comparison.txt``; the evidence and fault lanes also write
``run_identity.txt``, ``head_wheel_provenance.txt`` and ``fault_provenance.txt``.
They are produced by different jobs, so nothing in the page builder noticed when
a new wheel was paired with an old run. This checker requires the source SHA,
wheel name and wheel SHA-256 to agree across every file and verifies the
payload comparison against the two committed member lists.

``--self-test`` first checks that the committed evidence is consistent, then
rewrites a copy with a stale head and a fresh wheel and requires a rejection.
"""

from __future__ import annotations

import argparse
import re
import shutil
import sys
import tempfile
from pathlib import Path

FILES = (
    "head_run_identity.txt",
    "wheel_provenance.txt",
    "head_wheel_provenance.txt",
    "run_identity.txt",
    "fault_provenance.txt",
    "wheel_payload_comparison.txt",
    "wheel_payload.txt",
    "fault_payload.txt",
)


def key_values(path: Path) -> dict[str, str]:
    found: dict[str, str] = {}
    for line in path.read_text().splitlines():
        if line.startswith("  "):
            continue
        if "=" in line:
            key, value = line.split("=", 1)
            found[key.strip()] = value.strip()
        elif ": " in line:
            key, value = line.split(": ", 1)
            found.setdefault(key.strip(), value.strip())
    return found


def payload_members(path: Path) -> dict[str, str]:
    members: dict[str, str] = {}
    for line in path.read_text().splitlines():
        match = re.fullmatch(r"  (\S+) ([0-9a-f]{64})", line)
        if match:
            members[match.group(1)] = match.group(2)
    return members


def _field(values: dict[str, str], key: str, source: str, errors: list[str]) -> str:
    value = values.get(key)
    if not value:
        errors.append(f"{source} has no {key}")
        return ""
    return value


def check(evidence: Path) -> list[str]:
    errors: list[str] = []
    for name in FILES:
        if not (evidence / name).is_file():
            errors.append(f"missing {name}")
    if errors:
        return errors

    head = key_values(evidence / "head_run_identity.txt")
    wheel = key_values(evidence / "wheel_provenance.txt")
    head_wheel = key_values(evidence / "head_wheel_provenance.txt")
    run = key_values(evidence / "run_identity.txt")
    fault = key_values(evidence / "fault_provenance.txt")
    comparison = key_values(evidence / "wheel_payload_comparison.txt")

    heads = {
        "head_run_identity": _field(head, "head", "head_run_identity.txt", errors),
        "wheel_provenance": _field(wheel, "head", "wheel_provenance.txt", errors),
        "head_wheel_provenance": _field(
            head_wheel, "head", "head_wheel_provenance.txt", errors
        ),
        "run_identity": _field(run, "head", "run_identity.txt", errors),
        "fault_provenance": _field(fault, "head", "fault_provenance.txt", errors),
    }
    if len(set(heads.values())) != 1:
        errors.append(
            "the provenance files name different measured sources: "
            + ", ".join(f"{name}={sha or '?'}" for name, sha in heads.items())
        )

    wheel_name = _field(head, "wheel_name", "head_run_identity.txt", errors)
    wheel_sha = _field(head, "wheel_sha256", "head_run_identity.txt", errors)
    for source, values in (
        ("wheel_provenance.txt", wheel),
        ("head_wheel_provenance.txt", head_wheel),
    ):
        if values.get("wheel") != wheel_name:
            errors.append(
                f"{source} wheel {values.get('wheel')!r} != head wheel {wheel_name!r}"
            )
        if values.get("sha256") != wheel_sha:
            errors.append(
                f"{source} sha256 {values.get('sha256')!r} != head wheel {wheel_sha!r}"
            )
    if comparison.get("left wheel") != wheel_name:
        errors.append(
            "wheel_payload_comparison.txt left wheel does not match the head wheel"
        )
    if comparison.get("left sha256") != wheel_sha:
        errors.append(
            "wheel_payload_comparison.txt left sha256 does not match the head wheel"
        )

    if head.get("wheel_run") != wheel.get("run"):
        errors.append(
            f"head_run_identity wheel_run {head.get('wheel_run')!r} != "
            f"wheel_provenance run {wheel.get('run')!r}"
        )
    if head.get("evidence_run") and head["evidence_run"] != run.get("run"):
        errors.append(
            f"head_run_identity evidence_run {head['evidence_run']!r} != "
            f"run_identity run {run.get('run')!r}"
        )

    fault_sha = _field(fault, "sha256", "fault_provenance.txt", errors)
    fault_name = _field(fault, "wheel", "fault_provenance.txt", errors)
    if comparison.get("right wheel") != fault_name:
        errors.append(
            "wheel_payload_comparison.txt right wheel does not match the fault wheel"
        )
    if comparison.get("right sha256") != fault_sha:
        errors.append(
            "wheel_payload_comparison.txt right sha256 does not match the fault wheel"
        )

    compared = comparison.get("payload members compared (all but RECORD and SBOM)")
    identical = comparison.get("payload members byte-identical")
    if not compared or not identical:
        errors.append("wheel_payload_comparison.txt has no payload counts")
    else:
        match = re.fullmatch(r"(\d+)/(\d+)", identical)
        if not match or match.group(1) != match.group(2) or match.group(2) != compared:
            errors.append(
                f"payload comparison is not complete: {identical} of {compared}"
            )
        if int(compared) != len(payload_members(evidence / "wheel_payload.txt")):
            errors.append(
                "wheel_payload_comparison.txt count does not match wheel_payload.txt"
            )

    left_payload = payload_members(evidence / "wheel_payload.txt")
    right_payload = payload_members(evidence / "fault_payload.txt")
    if not left_payload or not right_payload:
        errors.append("a committed payload list is empty")
    elif left_payload != right_payload:
        only_left = sorted(set(left_payload) - set(right_payload))
        only_right = sorted(set(right_payload) - set(left_payload))
        changed = sorted(
            name
            for name in set(left_payload) & set(right_payload)
            if left_payload[name] != right_payload[name]
        )
        errors.append(
            "committed payload members differ: "
            f"only-left={only_left} only-right={only_right} changed={changed}"
        )

    for name, key in (
        ("wheel_payload.txt", "wheel sha256"),
        ("wheel_provenance_payload.txt", "wheel sha256"),
    ):
        path = evidence / name
        if path.is_file():
            values = key_values(path)
            if values.get(key) != wheel_sha:
                errors.append(f"{name} does not describe the head wheel")
    if (evidence / "fault_payload.txt").is_file():
        values = key_values(evidence / "fault_payload.txt")
        if values.get("wheel sha256") != fault_sha:
            errors.append("fault_payload.txt does not describe the fault wheel")

    def count(source: str, values: dict[str, str], key: str) -> int | None:
        raw = values.get(key)
        if raw is None:
            return None
        try:
            return int(raw)
        except ValueError:
            errors.append(f"{source} {key} is not an integer: {raw!r}")
            return None

    expected = {
        ("pytest30.txt", "evidence_selected_passed"): head.get(
            "evidence_selected_passed"
        ),
        ("pytest30.txt", "evidence_selected_skipped"): head.get(
            "evidence_selected_skipped"
        ),
        ("pytest30_full.txt", "evidence_full_passed"): head.get("evidence_full_passed"),
        ("pytest30_full.txt", "evidence_full_skipped"): head.get(
            "evidence_full_skipped"
        ),
        ("faults.txt", "fault_passed"): head.get("fault_passed"),
        ("faults.txt", "fault_skipped"): head.get("fault_skipped"),
    }
    for (name, key), claimed in expected.items():
        path = evidence / name
        if claimed is None or not path.is_file():
            errors.append(f"{name} or head_run_identity {key} is missing")
            continue
        match = re.search(r"(\d+) passed", path.read_text())
        skipped = re.search(r"(\d+) skipped", path.read_text())
        actual = int(match.group(1)) if match else None
        actual_skipped = int(skipped.group(1)) if skipped else 0
        want = int(claimed)
        if key.endswith("skipped"):
            if actual_skipped != want:
                errors.append(f"{name} skipped {actual_skipped} != {key} {want}")
        elif actual != want:
            errors.append(f"{name} passed {actual} != {key} {want}")

    if count("head_run_identity.txt", head, "wheel_selected_passed") is None:
        errors.append("head_run_identity.txt has no wheel_selected_passed")
    return errors


def self_test(evidence: Path) -> int:
    errors = check(evidence)
    if errors:
        print("provenance self-test: committed evidence is not consistent")
        for error in errors:
            print(" -", error)
        return 1
    with tempfile.TemporaryDirectory() as raw:
        copy = Path(raw)
        for name in FILES:
            shutil.copy2(evidence / name, copy / name)
        stale = (copy / "head_run_identity.txt").read_text()
        stale = re.sub(r"^head=.*$", "head=" + "0" * 40, stale, flags=re.MULTILINE)
        (copy / "head_run_identity.txt").write_text(stale)
        errors = check(copy)
        if not any("different measured sources" in error for error in errors):
            print("provenance self-test: a stale head mixed with a fresh wheel passed")
            return 1
    print(
        "provenance self-test: consistent evidence passes; stale head with fresh wheel is rejected"
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--evidence", type=Path, default=Path(__file__).parent / "evidence"
    )
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args(argv)
    if args.self_test:
        return self_test(args.evidence)
    errors = check(args.evidence)
    for error in errors:
        print("provenance error:", error)
    if not errors:
        print(f"provenance consistent: {args.evidence}")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
