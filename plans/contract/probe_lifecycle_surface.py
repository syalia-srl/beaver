"""Probe the manager lifecycle/factory surface of an installed 3.0 wheel.

Run with the interpreter of the wheel under test:

    python plans/contract/probe_lifecycle_surface.py --json out.json

It exits 0 when every bounded row this change targets is present, and 1 with
the exact missing rows otherwise. The same probe run against the parent wheel
is the negative control: it must list the missing rows, not pass.
"""

import argparse
import inspect
import json
import tempfile
from pathlib import Path

import beaver_spike

KINDS = {
    "dict": "dict",
    "list": "list",
    "queue": "queue",
    "log": "log",
    "blob": "blob",
    "docs": "documents",
    "vectors": "vectors",
    "sketch": "sketch",
    "graph": "graph",
    "channel": "channel",
    "events": "events",
}

FACTORIES = {
    "dict": lambda db: db.dict("probe"),
    "list": lambda db: db.list("probe"),
    "queue": lambda db: db.queue("probe"),
    "log": lambda db: db.log("probe"),
    "blob": lambda db: db.blob("probe"),
    "docs": lambda db: db.docs("probe"),
    "vectors": lambda db: db.vectors("probe"),
    "sketch": lambda db: db.sketch("probe"),
    "graph": lambda db: db.graph("probe"),
    "channel": lambda db: db.channel("probe"),
    "events": lambda db: db.events("probe"),
}

BASE = ("locked", "cache", "acquire", "release", "renew", "__aenter__", "__aexit__")


def inspect_surface():
    db = beaver_spike.AsyncBeaverDB(tempfile.mktemp(suffix=".db"))
    rows = {}
    for name in ("singleton", "cache"):
        rows[f"db.{name}"] = callable(getattr(type(db), name, None))
    for family, factory in FACTORIES.items():
        manager = factory(db)
        for member in BASE:
            rows[f"{family}.{member}"] = hasattr(manager, member)
        for member in ("_lock", "_internal_lock"):
            rows[f"{family}.{member}"] = hasattr(manager, member)
        if hasattr(manager, "_lock"):
            rows[f"{family}.lock_name"] = (
                getattr(manager._lock, "_lock_name", None)
                == f"__lock__{KINDS[family]}__probe"
            )
        if hasattr(manager, "_internal_lock"):
            rows[f"{family}.internal_lock_name"] = (
                getattr(manager._internal_lock, "_lock_name", None)
                == f"__internal_lock__{KINDS[family]}__probe"
            )
    rows["dict.is_system"] = hasattr(db.dict("probe"), "is_system")
    signature = (
        inspect.signature(beaver_spike.AsyncBeaverDB.singleton)
        if rows.get("db.singleton")
        else None
    )
    return {
        "implementation": "beaver_spike",
        "version": getattr(beaver_spike, "__version__", None),
        "file": "/".join(Path(beaver_spike.__file__).resolve().parts[-3:]),
        "singleton_signature": str(signature) if signature is not None else None,
        "rows": rows,
        "missing": sorted(name for name, present in rows.items() if not present),
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--json")
    parser.add_argument("--allow-missing", action="store_true")
    args = parser.parse_args()
    result = inspect_surface()
    if args.json:
        with open(args.json, "w", encoding="utf-8") as stream:
            json.dump(result, stream, indent=2, sort_keys=True)
            stream.write("\n")
    print(json.dumps(result, indent=2, sort_keys=True))
    if result["missing"] and not args.allow_missing:
        raise SystemExit(1)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
