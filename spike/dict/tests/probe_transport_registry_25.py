#!/usr/bin/env python3
"""Measure the 2.5 remote metadata for the five reviewed families.

Run with the interpreter that has ``beaver-db==2.5.0`` installed:

    "$REFERENCE_PYTHON" tests/probe_transport_registry_25.py

Pass ``--source <repo root>`` to import the 2.5 source that #75 measured
(``beaver/__init__.py`` there still reports 2.5.0) instead of the installed
wheel. That source carries the sketch routes 2.5 main added after the 2.5.0
release, so it is the only lane that can measure all 33 operations.

It prints one JSON object with the ``@expose`` route metadata and the
``@local_only`` reasons. The contract test compares that object with the 3.0
explicit registry, so route or local-only drift fails loudly.
"""

from __future__ import annotations

import argparse
import json
import sys


def family(cls):
    exposed = {}
    local_only = {}
    for name in dir(cls):
        method = getattr(cls, name)
        meta = getattr(method, "__beaver_endpoint__", None)
        reason = getattr(method, "__beaver_local_only__", None)
        if meta is not None:
            exposed[name] = {
                "path": meta.path,
                "method": meta.method,
                "cli_name": meta.cli_name,
                "cli_help": meta.cli_help,
                "body_param": meta.body_param,
            }
        if reason is not None:
            local_only[name] = reason
    return {"exposed": exposed, "local_only": local_only}


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--source",
        help="repo root holding the 2.5 source to import instead of the wheel",
    )
    args = parser.parse_args()
    if args.source:
        sys.path.insert(0, args.source)

    import beaver
    from beaver import dicts, lists, logs, queues, sketches

    payload = {
        "version": beaver.__version__,
        "source": beaver.__file__,
        "families": {
            "dict": family(dicts.AsyncBeaverDict),
            "list": family(lists.AsyncBeaverList),
            "queue": family(queues.AsyncBeaverQueue),
            "log": family(logs.AsyncBeaverLog),
            "sketch": family(sketches.AsyncBeaverSketch),
        },
    }
    print(json.dumps(payload, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
