"""Measure the native 1.x -> 2.5 list copy before and after the compact fix.

The parent wheel chains ``fracdex::between(previous, None)`` for every copied
row; the head wheel writes a fixed-width compact run. Each size is migrated in
its own child process from an identical synthetic archive, so wall time and
peak RSS describe one migration and not a warmed shared interpreter. The source
hash is compared before and after every run, and the ordered values, key bytes,
longest key and output file size are recorded from the resulting database.

Run with the interpreters that carry the two wheels::

    python benchmarks/list_migration_cost.py \
        --before-python /venv-parent/bin/python --before-wheel parent.whl \
        --after-python /venv-head/bin/python --after-wheel head.whl \
        --sizes 1000,8000,30000 --after-sizes 1000,8000,30000,60000,120000 \
        --out /tmp/list-migration-cost.json --markdown /tmp/list-migration-cost.md
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import zipfile
from pathlib import Path

DDL = """
CREATE TABLE beaver_blobs (
    store_name TEXT NOT NULL, key TEXT NOT NULL, data BLOB NOT NULL,
    metadata TEXT, PRIMARY KEY (store_name, key));
CREATE TABLE beaver_collection_versions (
    collection_name TEXT PRIMARY KEY, base_version INTEGER NOT NULL DEFAULT 0);
CREATE TABLE beaver_collections (
    collection TEXT NOT NULL, item_id TEXT NOT NULL, item_vector BLOB,
    metadata TEXT, PRIMARY KEY (collection, item_id));
CREATE TABLE beaver_dicts (
    dict_name TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
    expires_at REAL, PRIMARY KEY (dict_name, key));
CREATE TABLE beaver_edges (
    collection TEXT NOT NULL, source_item_id TEXT NOT NULL,
    target_item_id TEXT NOT NULL, label TEXT NOT NULL, metadata TEXT,
    PRIMARY KEY (collection, source_item_id, target_item_id, label));
CREATE VIRTUAL TABLE beaver_fts_index USING fts5(
    collection, item_id, field_path, field_content, tokenize = 'porter');
CREATE TABLE beaver_lists (
    list_name TEXT NOT NULL, item_order REAL NOT NULL, item_value TEXT NOT NULL,
    PRIMARY KEY (list_name, item_order));
CREATE TABLE beaver_lock_waiters (
    lock_name TEXT NOT NULL, waiter_id TEXT NOT NULL, requested_at REAL NOT NULL,
    expires_at REAL NOT NULL, PRIMARY KEY (lock_name, requested_at));
CREATE TABLE beaver_logs (
    log_name TEXT NOT NULL, timestamp REAL NOT NULL, data TEXT NOT NULL,
    PRIMARY KEY (log_name, timestamp));
CREATE TABLE beaver_manager_versions (
    namespace TEXT PRIMARY KEY, version INTEGER NOT NULL DEFAULT 0);
CREATE TABLE beaver_priority_queues (
    queue_name TEXT NOT NULL, priority REAL NOT NULL, timestamp REAL NOT NULL,
    data TEXT NOT NULL);
CREATE TABLE beaver_pubsub_log (
    timestamp REAL PRIMARY KEY, channel_name TEXT NOT NULL,
    message_payload TEXT NOT NULL);
CREATE TABLE beaver_sketches (
    name TEXT PRIMARY KEY, type TEXT NOT NULL, capacity INTEGER NOT NULL,
    error_rate REAL NOT NULL, data BLOB NOT NULL);
CREATE TABLE beaver_trigrams (
    collection TEXT NOT NULL, item_id TEXT NOT NULL, field_path TEXT NOT NULL,
    trigram TEXT NOT NULL, PRIMARY KEY (collection, field_path, trigram, item_id));
CREATE TABLE beaver_vector_change_log (
    log_id INTEGER PRIMARY KEY AUTOINCREMENT, collection_name TEXT NOT NULL,
    item_id TEXT NOT NULL, operation_type INTEGER NOT NULL);
"""


def digest(path: Path) -> str:
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def wheel_identity(wheel: Path) -> dict:
    """The distribution, version and import package a wheel actually ships."""
    with zipfile.ZipFile(wheel) as archive:
        names = archive.namelist()
        metadata_name = next(
            name for name in names if name.endswith(".dist-info/METADATA")
        )
        metadata = archive.read(metadata_name).decode("utf-8")
        packages = sorted(
            {
                name.split("/", 1)[0]
                for name in names
                if name.endswith("/__init__.py") and "/" in name
            }
        )
    fields = dict(
        line.split(": ", 1)
        for line in metadata.splitlines()
        if line.startswith(("Name: ", "Version: "))
    )
    if len(packages) != 1:
        raise SystemExit(f"{wheel.name} ships import packages {packages}")
    return {
        "module": packages[0],
        "distribution": fields["Name"],
        "version": fields["Version"],
    }


def make_fixture(path: Path, items: int) -> None:
    """Build one 1.x archive with a large list plus every other table."""
    connection = sqlite3.connect(path)
    try:
        connection.executescript(DDL)
        connection.execute(
            "INSERT INTO beaver_dicts VALUES "
            "('__metadata__', 'version', '\"1.3.0\"', NULL)"
        )
        connection.executemany(
            "INSERT INTO beaver_dicts VALUES ('settings', ?, ?, NULL)",
            [(f"k{index}", json.dumps(f"v{index}")) for index in range(20)],
        )
        connection.executemany(
            "INSERT INTO beaver_lists VALUES ('bulk', ?, ?)",
            [(index + 1.0, json.dumps(f"item-{index:07}")) for index in range(items)],
        )
        connection.executemany(
            "INSERT INTO beaver_lists VALUES ('small', ?, ?)",
            [(index + 1.0, json.dumps(f"small-{index}")) for index in range(3)],
        )
        connection.execute(
            "INSERT INTO beaver_logs VALUES ('audit', 1.5, '{\"actor\":\"ana\"}')"
        )
        connection.execute(
            "INSERT INTO beaver_blobs VALUES ('media', 'k1', x'0001ff', '{\"n\":1}')"
        )
        connection.execute(
            "INSERT INTO beaver_collections VALUES "
            "('chunks', 'item-1', x'0000803f00000040', "
            '\'{"doc_name":"letter.pdf","content":"Habana"}\')'
        )
        connection.execute(
            "INSERT INTO beaver_priority_queues VALUES ('jobs', 1.0, 2.0, '\"first\"')"
        )
        connection.execute(
            "INSERT INTO beaver_sketches VALUES "
            "('seen', 'approx_set', 1000, 0.01, x'01020304')"
        )
        connection.execute(
            "INSERT INTO beaver_edges VALUES ('g', 'a', 'b', 'knows', '{\"w\":1}')"
        )
        connection.execute(
            "INSERT INTO beaver_trigrams VALUES ('chunks', 'item-1', 'content', 'hab')"
        )
        connection.commit()
    finally:
        connection.close()


def list_stats(path: Path, name: str) -> dict:
    connection = sqlite3.connect(path)
    try:
        count, key_bytes, longest = connection.execute(
            "SELECT count(*), coalesce(sum(length(item_order)), 0), "
            "coalesce(max(length(item_order)), 0) "
            "FROM __beaver_lists__ WHERE list_name=?",
            (name,),
        ).fetchone()
        values = [
            row[0]
            for row in connection.execute(
                "SELECT item_value FROM __beaver_lists__ "
                "WHERE list_name=? ORDER BY item_order",
                (name,),
            )
        ]
        keys = [
            row[0]
            for row in connection.execute(
                "SELECT item_order FROM __beaver_lists__ "
                "WHERE list_name=? ORDER BY item_order LIMIT 3",
                (name,),
            )
        ]
        last = [
            row[0]
            for row in connection.execute(
                "SELECT item_order FROM __beaver_lists__ "
                "WHERE list_name=? ORDER BY item_order DESC LIMIT 3",
                (name,),
            )
        ][::-1]
    finally:
        connection.close()
    return {
        "rows": count,
        "key_bytes": key_bytes,
        "max_key_chars": longest,
        "first_keys": keys,
        "last_keys": last,
        "values_sha256": hashlib.sha256("\n".join(values).encode("utf-8")).hexdigest(),
    }


def child_migrate(
    source: Path,
    destination: Path,
    result: Path,
    module: str,
    distribution: str,
    expected_version: str,
) -> int:
    """Run one migration in a fresh interpreter and report time and peak RSS."""
    import asyncio
    import importlib
    import importlib.metadata
    import importlib.util
    import resource

    spec = importlib.util.find_spec(module)
    if spec is None or spec.origin is None:
        raise SystemExit(f"{module} is not importable in {sys.executable}")
    other = "beaver_spike" if module == "beaver" else "beaver"
    if importlib.util.find_spec(other) is not None:
        raise SystemExit(
            f"{other} is importable beside {module}; the sides are aliased"
        )
    installed = importlib.metadata.version(distribution)
    if installed != expected_version:
        raise SystemExit(
            f"{distribution} is {installed}, not the wheel's {expected_version}"
        )
    location = Path(spec.origin).resolve()
    if "site-packages" not in location.parts:
        raise SystemExit(f"{module} resolved outside site-packages: {location}")
    if "spike/dict/python" in str(location):
        raise SystemExit(f"{module} resolved to the source checkout: {location}")
    migrate = importlib.import_module(f"{module}.migrate")

    started = time.perf_counter()
    report = asyncio.run(migrate.migrate_database(str(source), str(destination)))
    elapsed = time.perf_counter() - started
    result.write_text(
        json.dumps(
            {
                "elapsed_s": elapsed,
                "total_rows": report.total_rows,
                "list_rows": report.lists.get("bulk", 0),
                "maxrss_kb": resource.getrusage(resource.RUSAGE_SELF).ru_maxrss,
                "module": module,
                "module_path": str(location),
                "distribution": distribution,
                "version": installed,
            }
        )
    )
    return 0


def run_one(
    python: str,
    wheel: Path,
    side: str,
    size: int,
    source: Path,
    root: Path,
) -> dict:
    destination = root / f"{side}-{size}.db"
    result = root / f"{side}-{size}.json"
    before = digest(source)
    identity = wheel_identity(wheel)
    command = [
        python,
        "-E",
        "-s",
        str(Path(__file__).resolve()),
        "child-migrate",
        str(source),
        str(destination),
        str(result),
        identity["module"],
        identity["distribution"],
        identity["version"],
    ]
    started = time.perf_counter()
    completed = subprocess.run(command, capture_output=True, text=True, timeout=1800)
    wall = time.perf_counter() - started
    if completed.returncode != 0:
        raise SystemExit(
            f"{side} {size}: migration failed\n{completed.stdout}\n{completed.stderr}"
        )
    measured = json.loads(result.read_text())
    unchanged = digest(source) == before
    if not unchanged:
        raise SystemExit(f"{side} {size}: the migration wrote the source")
    bulk = list_stats(destination, "bulk")
    small = list_stats(destination, "small")
    return {
        "side": side,
        "size": size,
        "wheel": str(wheel),
        "wheel_sha256": digest(wheel),
        "module": measured["module"],
        "module_path": measured["module_path"],
        "distribution": measured["distribution"],
        "version": measured["version"],
        "elapsed_s": measured["elapsed_s"],
        "wall_s": wall,
        "total_rows": measured["total_rows"],
        "maxrss_kb": measured["maxrss_kb"],
        "output_bytes": destination.stat().st_size,
        "source_unchanged": unchanged,
        "bulk": bulk,
        "small": small,
    }


def sizes(value: str) -> list[int]:
    return [int(part) for part in value.split(",") if part]


def table(runs: list[dict], before_sizes: list[int], after_sizes: list[int]) -> str:
    by_side = {(run["side"], run["size"]): run for run in runs}
    every = sorted(set(before_sizes) | set(after_sizes))
    lines = [
        "| items | parent time s | parent key B | parent key max | "
        "head time s | head key B | head key max | output B before | output B after |",
        "|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for size in every:
        before = by_side.get(("parent", size))
        after = by_side.get(("head", size))
        cells = [f"| {size:,} "]
        if before is None:
            cells.append("| n/a | n/a | n/a ")
        else:
            cells.append(
                f"| {before['elapsed_s']:.3f} "
                f"| {before['bulk']['key_bytes']:,} "
                f"| {before['bulk']['max_key_chars']} "
            )
        if after is None:
            cells.append("| n/a | n/a | n/a ")
        else:
            cells.append(
                f"| {after['elapsed_s']:.3f} "
                f"| {after['bulk']['key_bytes']:,} "
                f"| {after['bulk']['max_key_chars']} "
            )
        cells.append(
            f"| {before['output_bytes'] if before else 'n/a'} "
            f"| {after['output_bytes'] if after else 'n/a'} |"
        )
        lines.append("".join(cells))
    return "\n".join(lines)


def main() -> int:
    if len(sys.argv) > 1 and sys.argv[1] == "child-migrate":
        return child_migrate(
            Path(sys.argv[2]),
            Path(sys.argv[3]),
            Path(sys.argv[4]),
            sys.argv[5],
            sys.argv[6],
            sys.argv[7],
        )

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before-python", required=True)
    parser.add_argument("--before-wheel", type=Path, required=True)
    parser.add_argument("--after-python", required=True)
    parser.add_argument("--after-wheel", type=Path, required=True)
    parser.add_argument("--sizes", default="1000,8000,30000")
    parser.add_argument("--after-sizes", default="1000,8000,30000,60000")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--markdown", type=Path, default=None)
    parser.add_argument("--workdir", type=Path, default=None)
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()

    before_sizes = sizes(args.sizes)
    after_sizes = sizes(args.after_sizes)
    runs: list[dict] = []
    root = Path(tempfile.mkdtemp(prefix="beaver-list-cost-", dir=args.workdir))
    try:
        for size in sorted(set(before_sizes) | set(after_sizes)):
            fixture = root / f"legacy-{size}.db"
            make_fixture(fixture, size)
            fixture_sha = digest(fixture)
            print(
                f"{size:>7,} rows fixture {fixture.stat().st_size / 1e6:.2f} MB "
                f"sha256 {fixture_sha[:12]}",
                flush=True,
            )
            for side, python, wheel, wanted in (
                ("parent", args.before_python, args.before_wheel, size in before_sizes),
                ("head", args.after_python, args.after_wheel, size in after_sizes),
            ):
                if not wanted:
                    continue
                run = run_one(python, wheel, side, size, fixture, root)
                runs.append(run)
                print(
                    f"  {side:>6}: {run['elapsed_s']:8.3f} s "
                    f"keys {run['bulk']['key_bytes']:>12,} B "
                    f"max {run['bulk']['max_key_chars']:>5} chars "
                    f"output {run['output_bytes'] / 1e6:8.2f} MB "
                    f"rss {run['maxrss_kb'] / 1024:6.1f} MB "
                    f"{run['distribution']}=={run['version']} "
                    f"import {run['module']}",
                    flush=True,
                )
    finally:
        if args.keep:
            print(f"kept {root}", flush=True)
        else:
            shutil.rmtree(root, ignore_errors=True)

    report = {
        "before_wheel": {
            "path": str(args.before_wheel),
            "sha256": digest(args.before_wheel),
        },
        "after_wheel": {
            "path": str(args.after_wheel),
            "sha256": digest(args.after_wheel),
        },
        "runs": runs,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, indent=2) + "\n")
    text = table(runs, before_sizes, after_sizes)
    if args.markdown is not None:
        args.markdown.write_text(text + "\n")
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
