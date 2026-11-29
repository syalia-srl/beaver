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
        if wasm[start : start + length] != b"__llvm_covfun":
            continue
        start += length
        hashes = {}
        offset = 0
        while start + offset < end:
            name, length, signature, _ = struct.unpack_from(
                "<QIQQ", wasm, start + offset
            )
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
    print(
        f"{len(records)} LLVM counter arrays with {sum(row[3] for row in records)} counters"
    )


def report(args):
    layout = json.loads(args.layout.read_text())
    snapshots = json.loads(args.counters.read_text())
    windows = sum(record["context"] == "window" for record in snapshots)
    workers = sum(record["context"] == "worker" for record in snapshots)
    assert windows and workers and windows + workers == len(snapshots), (
        windows,
        workers,
    )
    captures = [record["counters"] for record in snapshots]
    assert captures and all(len(capture) == len(layout) for capture in captures)
    with args.profile.open("w") as profile:
        for index, (name, signature, _, count) in enumerate(layout):
            rows = [capture[index] for capture in captures]
            assert all(len(row) == count for row in rows)
            counter_lines = "\n".join(
                str(sum(map(int, values))) for values in zip(*rows)
            )
            profile.write(f"{name}\n{signature}\n{count}\n{counter_lines}\n\n")
    print(
        f"{len(captures)} browser snapshots ({workers} workers, {windows} windows) "
        f"across {len(layout)} LLVM counter arrays"
    )


def lines(args):
    diff = subprocess.check_output(
        ["git", "diff", "--no-ext-diff", "-U0", args.base, "--", str(args.source)],
        text=True,
    )
    changed = set()
    for start, count in re.findall(r"^@@ .* \+(\d+)(?:,(\d+))? @@", diff, re.MULTILINE):
        changed.update(range(int(start), int(start) + int(count or 1)))
    hits = {
        int(line): int(count) > 0
        for line, count in re.findall(
            r"^DA:(\d+),(\d+)$", args.lcov.read_text(), re.MULTILINE
        )
    }
    assert hits, "no LCOV source line records"
    incomplete = False
    for title, scope in (
        ("whole Rust browser binding", hits),
        ("changed Rust binding", changed),
    ):
        measured = sorted(set(hits).intersection(scope))
        missed = [line for line in measured if not hits[line]]
        incomplete |= bool(missed)
        count = len(measured) - len(missed)
        print(
            f"{title}: {count}/{len(measured)} executable lines ({count / len(measured):.2%})"
        )
        print(f"  uncovered lines: {', '.join(map(str, missed)) or 'none'}")

    # Every browser import reads a memory Cursor and every export writes to
    # BufferOutput. The scanner creates the only Error::Io this adapter can
    # receive, with InvalidData. Storage errors use SQLite or Worker variants.
    unreachable = (
        'Error::Io(e) if e.kind() == io::ErrorKind::InvalidData => "INVALID_DATA",'
    )
    source = args.source.read_text().splitlines()
    branches = [
        (int(line), arm, int(count) if count != "-" else 0)
        for line, arm, count in re.findall(
            r"^BRDA:(\d+),\d+,(\d+),(\d+|-)$", args.lcov.read_text(), re.MULTILINE
        )
    ]
    assert branches, "no LCOV branch records"
    physical = [
        (line, arm)
        for line, arm, count in branches
        if not count and arm == "1" and source[line - 1].strip() == unreachable
    ]
    missing = [
        (line, arm)
        for line, arm, count in branches
        if not count and (line, arm) not in physical
    ]
    hit = sum(count > 0 for _, _, count in branches)
    print(
        f"Rust LLVM branch outcomes: {hit}/{len(branches)} raw, "
        f"{hit}/{len(branches) - len(physical)} reachable"
    )
    print(f"  physically unreachable (line, arm): {physical or 'none'}")
    print(f"  uncovered reachable (line, arm): {missing or 'none'}")
    if incomplete or missing:
        raise SystemExit("whole Rust browser binding coverage is incomplete")


def regions(args):
    binding = args.source.resolve()
    source = binding.read_text().splitlines()
    data = json.loads(args.report.read_text())["data"][0]
    all_regions, hits = set(), set()
    for function in data["functions"]:
        files = [Path(name).resolve() for name in function["filenames"]]
        for line, col, end_line, end_col, count, file, _, kind in function["regions"]:
            if kind == 0 and files[file] == binding:
                position = (line, col, end_line, end_col)
                all_regions.add(position)
                if count:
                    hits.add(position)
    assert all_regions, "no LLVM source regions"

    # The final ? on each exact source line propagates an error that cannot
    # occur for these serializers or scalar results. Keep the raw denominator.
    infallible = {
        # SQLite page geometry bounds its row count below JS's safe limit.
        '"count" => return Ok(Some(portable_json(list.count().await?)?)),',
        '"contains" => return Ok(Some(portable_json(list.contains(value()?).await?)?)),',
        # Built-in JSON values and string keys written to memory.
        "Ok(serde_json::to_string(&values)?)",
        "let text = serde_json::to_string(&value)?;",
        # queue_json rejects nonfinite fields, so both finite-float writers
        # cannot fail.
        "serde_json::to_string(&item.priority)?,",
        "serde_json::to_string(&item.timestamp)?,",
    }
    physical = set()
    for line, col, end_line, end_col in all_regions - hits:
        text = source[line - 1]
        if text.strip() in infallible and line == end_line and end_col == col + 1:
            if col == text.rfind("?") + 1:
                physical.add((line, col, end_line, end_col))
    missing = all_regions - hits - physical
    print(
        f"Rust LLVM regions: {len(hits)}/{len(all_regions)} raw, "
        f"{len(hits)}/{len(all_regions) - len(physical)} reachable"
    )
    print(
        f"  physically unreachable (line, column): {sorted(p[:2] for p in physical) or 'none'}"
    )
    print(
        f"  uncovered reachable (line, column): {sorted(p[:2] for p in missing) or 'none'}"
    )
    if missing:
        raise SystemExit("whole Rust browser binding region coverage is incomplete")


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
    regions_command = commands.add_parser("regions")
    regions_command.add_argument("report", type=Path)
    regions_command.set_defaults(command=regions)
    for check in (lines_command, regions_command):
        check.add_argument("--source", type=Path, default=Path("src/web.rs"))
    args = parser.parse_args()
    args.command(args)
