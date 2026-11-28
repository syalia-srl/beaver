"""Translate browser-read LLVM counters into a profile for the linked Wasm object."""

import argparse
import hashlib
import json
import re
import struct
import subprocess
from pathlib import Path


def uleb(wasm, offset):
    value = shift = 0
    while True:
        byte = wasm[offset]
        offset += 1
        value |= (byte & 127) << shift
        if byte < 128:
            return value, offset
        shift += 7


def coverage_hashes(wasm):
    """LLVM CovMap V3 stores one packed function record in __llvm_covfun."""
    assert wasm[:8] == b"\x00asm\x01\x00\x00\x00"
    cursor = 8
    while cursor < len(wasm):
        section = wasm[cursor]
        size, start = uleb(wasm, cursor + 1)
        cursor = end = start + size
        if section != 0:
            continue
        length, start = uleb(wasm, start)
        if wasm[start:start + length] != b"__llvm_covfun":
            continue
        start += length
        hashes = {}
        offset = 0
        while start + offset < end:
            name, length, signature, _ = struct.unpack_from("<QIQQ", wasm, start + offset)
            hashes.setdefault(name, set()).add(signature)
            offset = (offset + 28 + length + 7) & ~7
        return hashes
    raise ValueError("no LLVM function coverage map")


def prepare(args):
    hashes = coverage_hashes(args.wasm.read_bytes())
    table = subprocess.check_output([args.objdump, "-t", args.wasm], text=True)
    pattern = r"^(\w+)\s+l\s+O DATA\s+(\w+)\s+.*?__profc_(\S+)$"
    records = []
    unmatched = []
    for address, length, name in re.findall(pattern, table, re.MULTILINE):
        identifier = int.from_bytes(hashlib.md5(name.encode()).digest()[:8], "little")
        signatures = hashes.get(identifier)
        if signatures is None:
            unmatched.append(name)
            continue
        if len(signatures) != 1:
            raise ValueError(f"ambiguous LLVM profile hash for {name}")
        records.append([name, signatures.pop(), int(address, 16), int(length, 16) // 8])
        hashes.pop(identifier)
    assert records and not unmatched, (len(records), unmatched)
    args.layout.write_text(json.dumps(records))
    print(f"{len(records)} LLVM counter arrays with {sum(row[3] for row in records)} counters")


def report(args):
    layout = json.loads(args.layout.read_text())
    captures = json.loads(args.counters.read_text())
    assert captures and all(len(capture) == len(layout) for capture in captures)
    with args.profile.open("w") as profile:
        for index, (name, signature, _, count) in enumerate(layout):
            rows = [capture[index] for capture in captures]
            assert all(len(row) == count for row in rows)
            counter_lines = "\n".join(str(sum(map(int, values))) for values in zip(*rows))
            profile.write(f"{name}\n{signature}\n{count}\n{counter_lines}\n\n")
    print(f"{len(captures)} worker snapshots across {len(layout)} LLVM counter arrays")


def lines(args):
    diff = subprocess.check_output(
        ["git", "diff", "--no-ext-diff", "-U0", args.base, "--", "src/web.rs"],
        text=True,
    )
    changed = set()
    for start, count in re.findall(r"^@@ .* \+(\d+)(?:,(\d+))? @@", diff, re.MULTILINE):
        changed.update(range(int(start), int(start) + int(count or 1)))
    hits = {
        int(line): int(count) > 0
        for line, count in re.findall(r"^DA:(\d+),(\d+)$", args.lcov.read_text(), re.MULTILINE)
    }
    assert hits, "no LCOV source line records"
    for title, scope in (("whole Rust browser binding", hits), ("changed Rust binding", changed)):
        measured = sorted(set(hits).intersection(scope))
        missed = [line for line in measured if not hits[line]]
        count = len(measured) - len(missed)
        print(f"{title}: {count}/{len(measured)} executable lines ({count / len(measured):.2%})")
        print(f"  uncovered lines: {', '.join(map(str, missed)) or 'none'}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(required=True)
    prepare_command = commands.add_parser("prepare")
    prepare_command.add_argument("wasm", type=Path)
    prepare_command.add_argument("layout", type=Path)
    prepare_command.add_argument("--objdump", required=True)
    prepare_command.set_defaults(command=prepare)
    report_command = commands.add_parser("report")
    for arg in ("layout", "counters", "profile"):
        report_command.add_argument(arg, type=Path)
    report_command.set_defaults(command=report)
    lines_command = commands.add_parser("lines")
    lines_command.add_argument("lcov", type=Path)
    lines_command.add_argument("--base", default="2b6ab9f")
    lines_command.set_defaults(command=lines)
    args = parser.parse_args()
    args.command(args)
