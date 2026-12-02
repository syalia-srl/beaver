"""Hash a wheel's code payload, or compare two wheels by payload.

A wheel's whole-file SHA-256 is not reproducible: RECORD carries timestamps and
the SBOM embeds build metadata. Two lanes can therefore build the same source
into wheels with different whole-wheel hashes. This module hashes every member
except RECORD and the SBOM, and compares that payload instead of calling the
whole-wheel hashes equal.
"""

from __future__ import annotations

import argparse
import hashlib
import sys
import zipfile
from pathlib import Path

EXCLUDED_SUFFIXES = ("/RECORD",)
EXCLUDED_PARTS = ("/sboms/",)


def is_excluded(name: str) -> bool:
    return name.endswith(EXCLUDED_SUFFIXES) or any(
        part in name for part in EXCLUDED_PARTS
    )


def payload(path: Path) -> dict[str, str]:
    with zipfile.ZipFile(path) as archive:
        members = {
            name: hashlib.sha256(archive.read(name)).hexdigest()
            for name in archive.namelist()
            if not is_excluded(name)
        }
    if not members:
        raise SystemExit(f"{path} has no payload members")
    return members


def tree_digest(members: dict[str, str]) -> str:
    text = "".join(f"{name} {digest}\n" for name, digest in sorted(members.items()))
    return hashlib.sha256(text.encode()).hexdigest()


def render(path: Path) -> str:
    members = payload(path)
    whole = hashlib.sha256(path.read_bytes()).hexdigest()
    lines = [
        f"wheel: {path.name}",
        f"wheel sha256: {whole}",
        f"payload members compared (all but RECORD and SBOM): {len(members)}",
        f"payload tree sha256: {tree_digest(members)}",
        "payload members:",
    ]
    lines.extend(f"  {name} {digest}" for name, digest in sorted(members.items()))
    return "\n".join(lines) + "\n"


def compare(left: Path, right: Path) -> str:
    first = payload(left)
    second = payload(right)
    names = sorted(set(first) | set(second))
    different = [name for name in names if first.get(name) != second.get(name)]
    lines = [
        "wheel payload comparison",
        f"left wheel: {left.name}",
        f"left sha256: {hashlib.sha256(left.read_bytes()).hexdigest()}",
        f"left payload tree sha256: {tree_digest(first)}",
        f"right wheel: {right.name}",
        f"right sha256: {hashlib.sha256(right.read_bytes()).hexdigest()}",
        f"right payload tree sha256: {tree_digest(second)}",
        f"payload members compared (all but RECORD and SBOM): {len(names)}",
        f"payload members byte-identical: {len(names) - len(different)}/{len(names)}",
    ]
    if different:
        lines.append("payload differences:")
        lines.extend(f"  {name}" for name in different)
    lines.append(
        "whole-wheel hashes are not expected to match: RECORD and the SBOM "
        "change per build; the code payload above is the comparison."
    )
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("wheel", type=Path)
    parser.add_argument("--compare", type=Path)
    parser.add_argument("--out", type=Path)
    args = parser.parse_args(argv)
    text = compare(args.wheel, args.compare) if args.compare else render(args.wheel)
    if args.out:
        args.out.write_text(text)
    sys.stdout.write(text)
    if args.compare and "payload differences:" in text:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
