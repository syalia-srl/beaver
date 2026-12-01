#!/usr/bin/env python3
"""Compare the 2.5 and 3.0 automatic-event oracle documents.

Exit 0 only when every case's channels, event names, payloads, envelope shape
and failure status match, except the differences recorded in
``RECORDED_DIFFERENCES``. Prints a compact summary and can write it as text.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

RECORDED_DIFFERENCES = {
    "vectors.delete.missing": (
        "2.5 deletes a missing vector and emits `delete`; the 3.0 vectors port"
        " raises Error::Missing by its own contract, so no event is written."
    )
}


def signature(case):
    return [
        (
            event["channel"],
            event["event"],
            json.dumps(event["payload"], sort_keys=True),
            event["id_hex"],
            event["timestamp_float"],
        )
        for event in case["events"]
    ]


def compare(reference, wheel):
    left = {case["name"]: case for case in reference["cases"]}
    right = {case["name"]: case for case in wheel["cases"]}
    if set(left) != set(right):
        return None, sorted(set(left) ^ set(right)), []
    unexpected = []
    for name in left:
        same_events = signature(left[name]) == signature(right[name])
        same_failure = (left[name]["error"] is None) == (right[name]["error"] is None)
        if (not same_events or not same_failure) and name not in RECORDED_DIFFERENCES:
            unexpected.append(name)
    return left, [], unexpected


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--reference", type=Path, required=True)
    parser.add_argument("--wheel", type=Path, required=True)
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()

    reference = json.loads(args.reference.read_text())
    wheel = json.loads(args.wheel.read_text())
    left, incomplete, unexpected = compare(reference, wheel)
    if left is None or incomplete or unexpected:
        print(f"oracle comparison failed: incomplete={incomplete} unexpected={unexpected}")
        return 1

    envelopes_25 = sum(len(case["events"]) for case in left.values())
    envelopes_30 = sum(len(case["events"]) for case in wheel["cases"])
    text = (
        "Automatic mutation-event oracle\n"
        f"Cases: {len(left)}\n"
        f"Envelopes: 2.5 {envelopes_25}, 3.0 {envelopes_30}\n"
        f"Recorded differences: {', '.join(sorted(RECORDED_DIFFERENCES))}\n"
        + "".join(
            f"  {name}: {reason}\n"
            for name, reason in sorted(RECORDED_DIFFERENCES.items())
        )
        + "Every other case matches on channel, event, payload, id shape,"
        " timestamp shape and failure status.\n"
    )
    print(text, end="")
    if args.out:
        args.out.write_text(text, encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
