"""Translate browser-read LLVM counters into a profile for the linked Wasm object."""

import argparse
import hashlib
import json
import os
import re
import struct
import subprocess
import zlib
from pathlib import Path

COVFUN = b"__llvm_covfun"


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


def wasm_sections(wasm):
    """Yield (id, section start, body start, body end) for every Wasm section."""
    cursor = 8
    while cursor < len(wasm):
        start = cursor
        section = wasm[cursor]
        size, body = uleb(wasm, cursor + 1)
        cursor = end = body + size
        yield section, start, body, end


def section_name(wasm, body):
    length, start = uleb(wasm, body)
    return wasm[start : start + length], start + length


def skip_offset(wasm, cursor):
    """Skip an i32.const offset expression."""
    assert wasm[cursor] == 0x41, hex(wasm[cursor])
    cursor += 1
    while wasm[cursor] & 128:
        cursor += 1
    cursor += 1
    assert wasm[cursor] == 0x0B, hex(wasm[cursor])
    return cursor + 1


def data_segments(wasm, body, end):
    count, cursor = uleb(wasm, body)
    segments = []
    for _ in range(count):
        flags, cursor = uleb(wasm, cursor)
        if flags in (0, 2):
            if flags == 2:
                _, cursor = uleb(wasm, cursor)
            cursor = skip_offset(wasm, cursor)
        length, cursor = uleb(wasm, cursor)
        segments.append(wasm[cursor : cursor + length])
        cursor += length
    assert cursor == end, (cursor, end)
    return segments


def instrumented_names(wasm):
    """Return the name hashes in the object's __llvm_prf_names table.

    LLVM matches a coverage record to a profile function by the MD5 of the
    profile name. The table is a Wasm data segment named in the name section.
    """
    name_section = data_section = None
    for section, start, body, end in wasm_sections(wasm):
        if section == 11:
            data_section = (body, end)
        elif section == 0:
            name, body = section_name(wasm, body)
            if name == b"name":
                name_section = (body, end)
    assert name_section and data_section, (name_section, data_section)
    body, end = name_section
    cursor = body
    index = None
    while cursor < end:
        subsection = wasm[cursor]
        length, cursor = uleb(wasm, cursor + 1)
        stop = cursor + length
        if subsection == 9:
            count, item = uleb(wasm, cursor)
            for _ in range(count):
                position, item = uleb(wasm, item)
                size, item = uleb(wasm, item)
                if wasm[item : item + size] == b"__llvm_prf_names":
                    index = position
                item += size
        cursor = stop
    assert index is not None, "no __llvm_prf_names segment"
    blob = data_segments(wasm, *data_section)[index]
    names = []
    cursor = 0
    while cursor < len(blob):
        uncompressed, cursor = uleb(blob, cursor)
        compressed, cursor = uleb(blob, cursor)
        if compressed:
            chunk = zlib.decompress(blob[cursor : cursor + compressed])
            cursor += compressed
        else:
            chunk = blob[cursor : cursor + uncompressed]
            cursor += uncompressed
        names.extend(chunk.split(b"\x01"))
        while cursor < len(blob) and blob[cursor] == 0:
            cursor += 1
    return {
        int.from_bytes(hashlib.md5(name).digest()[:8], "little")
        for name in names
        if name
    }


def prune(args):
    """Drop coverage records that name no counter array and no profile name.

    An unused inline function can keep a non-dummy coverage record while the
    compiler omits its counter array and its __llvm_prf_names entry. llvm-cov
    aborts on the whole object when it cannot resolve such a name. The record
    can never contribute a hit, so remove it before export and leave every
    counted record untouched; the exact union pin fails if a row disappears.
    """
    wasm = args.wasm.read_bytes()
    names = instrumented_names(wasm)
    counters = {
        int.from_bytes(hashlib.md5(row[0].encode()).digest()[:8], "little")
        for row in json.loads(args.layout.read_text())
    }
    span = records = None
    for section, start, body, end in wasm_sections(wasm):
        if section != 0:
            continue
        name, body = section_name(wasm, body)
        if name != COVFUN:
            continue
        span, records = (start, end), []
        offset = 0
        length = end - body
        while offset + 28 <= length:
            name_hash, data_size = struct.unpack_from("<QI", wasm, body + offset)
            step = min((offset + 28 + data_size + 7) & ~7, length)
            assert step > offset, (offset, step, length)
            records.append((name_hash, wasm[body + offset : body + step]))
            offset = step
    assert records, "no LLVM function coverage map"
    kept = 0
    dropped = 0
    for name_hash, _ in records:
        if name_hash in names:
            kept += 1
            continue
        if name_hash in counters:
            raise ValueError(f"counters without a profile name: {name_hash:#x}")
        dropped += 1
    if not dropped:
        print(f"{kept} coverage records, none to drop")
        return
    content = (
        bytes([len(COVFUN)])
        + COVFUN
        + b"".join(record for name_hash, record in records if name_hash in names)
    )
    size = len(content)
    encoded = bytearray()
    while True:
        byte = size & 0x7F
        size >>= 7
        encoded.append(byte | (0x80 if size else 0))
        if not size:
            break
    stat = args.wasm.stat()
    args.wasm.write_bytes(
        wasm[: span[0]] + b"\x00" + bytes(encoded) + content + wasm[span[1] :]
    )
    os.utime(args.wasm, ns=(stat.st_atime_ns, stat.st_mtime_ns))
    print(f"{kept} coverage records, dropped {dropped} uncounted unnamed records")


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
    captures = json.loads(args.counters.read_text())
    assert captures and all(len(capture) == len(layout) for capture in captures)
    with args.profile.open("w") as profile:
        for index, (name, signature, _, count) in enumerate(layout):
            rows = [capture[index] for capture in captures]
            assert all(len(row) == count for row in rows)
            counter_lines = "\n".join(
                str(sum(map(int, values))) for values in zip(*rows)
            )
            profile.write(f"{name}\n{signature}\n{count}\n{counter_lines}\n\n")
    print(f"{len(captures)} worker snapshots across {len(layout)} LLVM counter arrays")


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
    prune_command = commands.add_parser("prune")
    prune_command.add_argument("wasm", type=Path)
    prune_command.add_argument("--layout", type=Path, required=True)
    prune_command.set_defaults(command=prune)
    args = parser.parse_args()
    args.command(args)
