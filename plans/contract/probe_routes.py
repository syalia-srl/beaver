"""Enumerate the routes FastAPI declares, without sending an HTTP request.

This is the evidence for the ``enumerated`` status on the wire rows: it builds
the app with ``create_app`` and reads ``app.openapi()["paths"]``. It does not
use ``TestClient``, ``httpx`` or a socket, and the JSON records
``http_requests: 0``. Executing one request per route remains a separate,
planned check.

Run it under the 2.5 interpreter with the worktree on ``PYTHONPATH`` for main,
or from a neutral directory with no ``PYTHONPATH`` for installed 2.5.0:

    PYTHONPATH=<worktree> $PY25 plans/contract/probe_routes.py \\
        --expected-operations 33 --expected-paths 29 \\
        --inventory plans/contract/inventory.py \\
        --json plans/contract/evidence/probe_routes_main.json

    (cd "$(mktemp -d)" && env -u PYTHONPATH $PY25 <worktree>/plans/contract/probe_routes.py \\
        --expected-operations 29 --expected-paths 25 \\
        --json plans/contract/evidence/probe_routes_installed.json)
"""

from __future__ import annotations

import argparse
import asyncio
import importlib.metadata
import json
import platform
import shutil
import sys
import tempfile
import warnings
from pathlib import Path

from beaver import AsyncBeaverDB, __version__ as beaver_version
from beaver.server import create_app


def artifact() -> dict:
    beaver_dir = Path(sys.modules["beaver"].__file__).parent
    result = {
        "beaver": beaver_version,
        "beaver_source": (
            "site-packages" if "site-packages" in beaver_dir.parts else "worktree"
        ),
        "python": platform.python_version(),
    }
    for package in ("fastapi", "starlette"):
        try:
            result[package] = importlib.metadata.version(package)
        except importlib.metadata.PackageNotFoundError:
            result[package] = None
    return result


def openapi_operations() -> tuple[list[tuple[str, str]], dict]:
    warnings.simplefilter("ignore")
    work = Path(tempfile.mkdtemp(prefix="beaver-routes-"))
    path = work / "routes.db"

    async def build() -> dict:
        db = await AsyncBeaverDB(str(path)).connect()
        try:
            return create_app(db).openapi()
        finally:
            await db.close()

    try:
        spec = asyncio.run(build())
    finally:
        shutil.rmtree(work, ignore_errors=True)
    operations = sorted(
        (route, method.upper())
        for route, item in spec.get("paths", {}).items()
        for method in item
        if method.lower()
        in {"get", "put", "post", "delete", "patch", "head", "options"}
    )
    return operations, spec


def manifest_operations(inventory_path: Path) -> list[tuple[str, str]]:
    sys.path.insert(0, str(inventory_path.parent))
    import inventory  # noqa: PLC0415 - only needed for the main comparison

    inventory.set_root(inventory_path.resolve().parents[2])
    return sorted(
        (row["route"], row["method"]) for row in inventory.server_operations()
    )


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--json", type=Path)
    parser.add_argument("--expected-operations", type=int)
    parser.add_argument("--expected-paths", type=int)
    parser.add_argument("--inventory", type=Path)
    args = parser.parse_args()

    operations, spec = openapi_operations()
    paths = sorted(spec.get("paths", {}))
    methods = {
        method: sum(1 for _, observed in operations if observed == method)
        for method in sorted({observed for _, observed in operations})
    }
    checks = {
        "operations_expected": args.expected_operations is None
        or len(operations) == args.expected_operations,
        "paths_expected": args.expected_paths is None
        or len(paths) == args.expected_paths,
        "no_http_requests": True,
    }
    payload = {
        "artifact": artifact(),
        "operations": len(operations),
        "paths": len(paths),
        "methods": methods,
        "route_list": [list(item) for item in operations],
        "http_requests": 0,
        "checks": checks,
    }
    problems: list[str] = []
    if args.expected_operations is not None and not checks["operations_expected"]:
        problems.append(
            f"{len(operations)} operations, expected {args.expected_operations}"
        )
    if args.expected_paths is not None and not checks["paths_expected"]:
        problems.append(f"{len(paths)} paths, expected {args.expected_paths}")
    if args.inventory:
        expected = manifest_operations(args.inventory)
        same = expected == operations
        checks["manifest_matches_openapi"] = same
        if not same:
            missing = sorted(set(expected) - set(operations))
            extra = sorted(set(operations) - set(expected))
            problems.append(
                f"manifest routes differ: missing {missing[:5]}, extra {extra[:5]}"
            )
    payload["ok"] = not problems
    text = json.dumps(payload, indent=1, sort_keys=True)
    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(text + "\n")
    print(text)
    print(
        f"routes enumerated: {len(operations)} operations over {len(paths)} paths, "
        f"0 HTTP requests; checks {sum(checks.values())}/{len(checks)}"
    )
    for problem in problems:
        print(f"FAIL {problem}", file=sys.stderr)
    return 0 if not problems else 1


if __name__ == "__main__":
    raise SystemExit(main())
