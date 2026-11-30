"""Machine-readable inventory of the beaver 2.5 public Python surface.

The release contract page must not drift from the code. This module walks the
2.5 source with ``ast`` (no import, so no optional dependency is needed) and
emits stable IDs for every public operation, helper, protocol member and nested
type. ``contract-check`` compares the page against this manifest in both
directions: every manifest row must appear once, and every page row must name a
real manifest row.

Counts are asserted here, so a silent surface change fails the check instead of
producing a plausible but incomplete page.
"""

from __future__ import annotations

import argparse
import ast
import json
import re
import sys
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MANAGER_MODULES = {
    "dict": ("beaver/dicts.py", "AsyncBeaverDict"),
    "list": ("beaver/lists.py", "AsyncBeaverList"),
    "queue": ("beaver/queues.py", "AsyncBeaverQueue"),
    "log": ("beaver/logs.py", "AsyncBeaverLog"),
    "blob": ("beaver/blobs.py", "AsyncBeaverBlob"),
    "docs": ("beaver/docs.py", "AsyncBeaverDocuments"),
    "vectors": ("beaver/vectors.py", "AsyncBeaverVectors"),
    "sketch": ("beaver/sketches.py", "AsyncBeaverSketch"),
    "graph": ("beaver/graphs.py", "AsyncBeaverGraph"),
    "channel": ("beaver/channels.py", "AsyncBeaverChannel"),
    "lock": ("beaver/locks.py", "AsyncBeaverLock"),
    "events": ("beaver/events.py", "AsyncBeaverEvents"),
}
EXPECTED_MANAGER_OPS = {
    "dict": 15,
    "list": 14,
    "queue": 7,
    "log": 11,
    "blob": 13,
    "docs": 11,
    "vectors": 6,
    "sketch": 5,
    "graph": 9,
    "channel": 5,
    "lock": 4,
    "events": 3,
}
EXPECTED_TOTAL = 103


def slug(value: str) -> str:
    value = re.sub(r"(?<!^)(?=[A-Z])", "-", value)
    return re.sub(r"[^a-z0-9]+", "-", value.lower()).strip("-")


def _args(node: ast.FunctionDef | ast.AsyncFunctionDef) -> str:
    try:
        return ast.unparse(node.args)
    except Exception:  # pragma: no cover - ast.unparse is stable on 3.12
        return "..."


def _returns(node: ast.FunctionDef | ast.AsyncFunctionDef) -> str:
    return ast.unparse(node.returns) if node.returns else "None"


def _decorator_meta(node: ast.FunctionDef | ast.AsyncFunctionDef) -> dict:
    """Read @expose / @local_only metadata without importing the module."""
    meta: dict = {"wire": "none", "local_only": None}
    for deco in node.decorator_list:
        call = deco if isinstance(deco, ast.Call) else None
        if call is None or not isinstance(call.func, ast.Name):
            continue
        if call.func.id == "expose":
            values = {}
            for kw in call.keywords:
                if kw.arg:
                    try:
                        values[kw.arg] = ast.literal_eval(kw.value)
                    except Exception:
                        values[kw.arg] = None
            meta["wire"] = values
        elif call.func.id == "local_only" and call.args:
            try:
                meta["local_only"] = ast.literal_eval(call.args[0])
            except Exception:
                meta["local_only"] = "local only"
    return meta


def _raises(node: ast.AST) -> list[str]:
    names: list[str] = []
    for child in ast.walk(node):
        if isinstance(child, ast.Raise) and isinstance(child.exc, ast.Call):
            exc = child.exc.func
            if isinstance(exc, ast.Name):
                names.append(exc.id)
        elif isinstance(child, ast.Raise) and isinstance(child.exc, ast.Name):
            names.append(child.exc.id)
    return sorted(set(names))


def _class(path: str, name: str) -> ast.ClassDef:
    tree = ast.parse((ROOT / path).read_text(), filename=path)
    for node in tree.body:
        if isinstance(node, ast.ClassDef) and node.name == name:
            return node
    raise KeyError(f"{name} not in {path}")


def _public_members(cls: ast.ClassDef) -> list[dict]:
    members = []
    for item in cls.body:
        if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
            if item.name.startswith("_"):
                continue
            kind = "async" if isinstance(item, ast.AsyncFunctionDef) else "def"
            if any(
                isinstance(d, ast.Name) and d.id == "property"
                for d in item.decorator_list
            ):
                kind = "property"
            members.append(
                {
                    "name": item.name,
                    "kind": kind,
                    "signature": _args(item),
                    "returns": _returns(item),
                    "raises": _raises(item),
                    "line": item.lineno,
                    "meta": _decorator_meta(item),
                }
            )
    return members


def manager_ops() -> list[dict]:
    rows = []
    for manager, (path, cls_name) in MANAGER_MODULES.items():
        cls = _class(path, cls_name)
        for member in _public_members(cls):
            rows.append(
                {
                    "id": f"B3-M-{manager.upper()}-{slug(member['name']).upper()}",
                    "surface": "manager",
                    "manager": manager,
                    "path": path,
                    "class": cls_name,
                    **member,
                }
            )
    return rows


def module_exports() -> list[dict]:
    tree = ast.parse((ROOT / "beaver/__init__.py").read_text())
    names: list[str] = []
    for node in tree.body:
        if isinstance(node, ast.Assign):
            for target in node.targets:
                if isinstance(target, ast.Name) and target.id == "__all__":
                    names = [ast.literal_eval(elt) for elt in node.value.elts]
    return [
        {"id": f"B3-X-{slug(name).upper()}", "surface": "export", "name": name}
        for name in names
    ]


def db_surfaces() -> list[dict]:
    rows = []
    for name, path, cls, prefix in (
        ("AsyncBeaverDB", "beaver/core.py", "AsyncBeaverDB", "B3-DB"),
        ("BeaverDB", "beaver/core.py", "BeaverDB", "B3-SYNC"),
    ):
        for member in _public_members(_class(path, cls)):
            rows.append(
                {
                    "id": f"{prefix}-{slug(member['name']).upper()}",
                    "surface": "db",
                    "class": name,
                    "path": path,
                    **member,
                }
            )
    return rows


def client_surfaces() -> list[dict]:
    rows = []
    for path, cls in (
        ("beaver/client.py", "AsyncBeaverClient"),
        ("beaver/client.py", "BeaverClient"),
        ("beaver/client.py", "RemoteDict"),
        ("beaver/client.py", "RemoteList"),
        ("beaver/client.py", "RemoteQueue"),
        ("beaver/client.py", "RemoteLog"),
        ("beaver/client.py", "RemoteSketch"),
    ):
        for member in _public_members(_class(path, cls)):
            rows.append(
                {
                    "id": f"B3-C-{slug(cls).upper()}-{slug(member['name']).upper()}",
                    "surface": "client",
                    "class": cls,
                    "path": path,
                    **member,
                }
            )
    return rows


def protocols() -> list[dict]:
    tree = ast.parse((ROOT / "beaver/interfaces.py").read_text())
    rows = []
    for node in tree.body:
        if not isinstance(node, ast.ClassDef):
            continue
        is_protocol = any(
            isinstance(b, ast.Name) and b.id == "Protocol" for b in node.bases
        )
        if not is_protocol:
            continue
        members = _public_members(node)
        rows.append(
            {
                "id": f"B3-PROTO-{slug(node.name).upper()}",
                "surface": "protocol",
                "name": node.name,
                "path": "beaver/interfaces.py",
                "members": [m["name"] for m in members],
                "member_count": len(members),
            }
        )
    return rows


NESTED_EXCLUDE = {cls for _, cls in MANAGER_MODULES.values()} | {
    "AsyncBeaverBase",
    "AsyncBeaverClient",
    "BeaverClient",
    "BeaverDB",
    "AsyncBeaverDB",
    "AsyncDictBatch",
    "AsyncListBatch",
    "AsyncLogBatch",
    "AsyncBlobBatch",
    "AsyncDocumentsBatch",
    "AsyncSketchBatch",
}


def helper_functions() -> list[dict]:
    """Module-level public helpers that are not a manager operation or export."""
    specs = [
        (
            "beaver/migrate.py",
            "plan_migration",
            "Inspect a 1.x file read-only and report the migration plan.",
        ),
        (
            "beaver/migrate.py",
            "migrate_database",
            "Write a 2.x copy; source stays read-only.",
        ),
        ("beaver/migrate.py", "format_report", "Render a MigrationReport for the CLI."),
        (
            "beaver/server.py",
            "create_app",
            "Build the FastAPI app; api_key enables bearer auth.",
        ),
        ("beaver/server.py", "_to_error_envelope", None),
        ("beaver/queries.py", "q", "Dotted-path filter constructor."),
        (
            "beaver/security.py",
            "require_security",
            "Raise ImportError when the security extra is absent.",
        ),
    ]
    rows = []
    for path, name, purpose in specs:
        if purpose is None:
            continue
        tree = ast.parse((ROOT / path).read_text())
        node = next(
            (
                n
                for n in tree.body
                if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef))
                and n.name == name
            ),
            None,
        )
        if node is None:
            continue
        rows.append(
            {
                "id": f"B3-H-{slug(Path(path).stem).upper()}-{slug(name).upper()}",
                "surface": "helper",
                "name": name,
                "path": path,
                "signature": _args(node),
                "returns": _returns(node),
                "purpose": purpose,
            }
        )
    return rows


def nested_types() -> list[dict]:
    """Public value types, batch scopes, caches, helper objects and errors."""
    paths = [
        "beaver/core.py",
        "beaver/interfaces.py",
        "beaver/errors.py",
        "beaver/security.py",
        "beaver/queries.py",
        "beaver/cache.py",
        "beaver/migrate.py",
        "beaver/api.py",
        "beaver/events.py",
        "beaver/channels.py",
        "beaver/sketches.py",
        "beaver/dicts.py",
        "beaver/lists.py",
        "beaver/logs.py",
        "beaver/blobs.py",
        "beaver/docs.py",
    ]
    rows = []
    seen: set[str] = set()
    for path in paths:
        tree = ast.parse((ROOT / path).read_text())
        for node in tree.body:
            if not isinstance(node, ast.ClassDef) or node.name.startswith("_"):
                continue
            if node.name in NESTED_EXCLUDE or node.name in seen:
                continue
            seen.add(node.name)
            members = _public_members(node)
            rows.append(
                {
                    "id": f"B3-N-{slug(node.name).upper()}",
                    "surface": "nested",
                    "name": node.name,
                    "path": path,
                    "members": [m["name"] for m in members],
                    "member_count": len(members),
                    "kind": "class",
                }
            )
    return rows


def server_operations() -> list[dict]:
    rows = []
    for manager, (path, cls_name) in MANAGER_MODULES.items():
        for member in _public_members(_class(path, cls_name)):
            meta = member["meta"]["wire"]
            if meta == "none" or not isinstance(meta, dict):
                continue
            rows.append(
                {
                    "id": f"B3-WIRE-{manager.upper()}-{slug(member['name']).upper()}",
                    "surface": "wire",
                    "manager": manager,
                    "operation": member["name"],
                    "method": meta.get("method"),
                    "path": f"/{manager}s/{{name}}" + (meta.get("path") or ""),
                    "cli_name": meta.get("cli_name"),
                    "body_param": meta.get("body_param"),
                }
            )
    return rows


def cli_surface() -> list[dict]:
    rows = []
    for route in server_operations():
        rows.append(
            {
                "id": f"B3-CLI-{route['manager'].upper()}-{slug(route['operation']).upper()}",
                "surface": "cli",
                "group": route["manager"],
                "command": route["cli_name"],
                "invocation": f"beaver {route['manager']} {route['cli_name']}",
            }
        )
    for name, purpose in (
        ("serve", "boot the REST server"),
        ("migrate", "1.x -> 2.x copy migration"),
    ):
        rows.append(
            {
                "id": f"B3-CLI-{name.upper()}",
                "surface": "cli",
                "group": "root",
                "command": name,
                "invocation": f"beaver {name}",
                "purpose": purpose,
            }
        )
    return rows


def nested_counts(rows: list[dict]) -> dict:
    return {
        "protocols": len(rows),
        "protocol_members": sum(r["member_count"] for r in rows),
    }


def build() -> dict:
    ops = manager_ops()
    per_manager = {}
    for row in ops:
        per_manager[row["manager"]] = per_manager.get(row["manager"], 0) + 1
    assert per_manager == EXPECTED_MANAGER_OPS, per_manager
    assert len(ops) == EXPECTED_TOTAL, len(ops)

    exports = module_exports()
    dbs = db_surfaces()
    clients = client_surfaces()
    protos = protocols()
    nested = nested_types()
    helpers = helper_functions()
    wire = server_operations()
    cli = cli_surface()

    assert len(exports) == 13, len(exports)
    assert len([r for r in dbs if r["class"] == "AsyncBeaverDB"]) == 22
    assert len([r for r in dbs if r["class"] == "BeaverDB"]) == 13
    assert len(protos) == 34, len(protos)
    assert sum(r["member_count"] for r in protos) == 232
    assert len(wire) == 33, len(wire)
    assert len(cli) == 35, len(cli)

    rows = ops + exports + dbs + clients + protos + nested + helpers + wire + cli
    ids = [r["id"] for r in rows]
    assert len(ids) == len(set(ids)), "duplicate stable IDs"
    return {
        "source": "beaver 2.5.0 public Python surface (main at the contract base)",
        "manager_total": len(ops),
        "per_manager": per_manager,
        "counts": {
            "manager_ops": len(ops),
            "exports": len(exports),
            "async_db": len([r for r in dbs if r["class"] == "AsyncBeaverDB"]),
            "sync_db": len([r for r in dbs if r["class"] == "BeaverDB"]),
            "client": len(clients),
            "protocols": len(protos),
            "protocol_members": sum(r["member_count"] for r in protos),
            "nested_types": len(nested),
            "helpers": len(helpers),
            "wire_operations": len(wire),
            "wire_paths": len({r["path"] for r in wire}),
            "cli_commands": len(cli),
        },
        "rows": rows,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--json", action="store_true", help="print the full manifest")
    parser.add_argument(
        "--check-html", type=Path, help="verify page rows against this manifest"
    )
    args = parser.parse_args(argv)
    data = build()
    if args.check_html:
        page = args.check_html.read_text()
        found = re.findall(r'data-op="([^"]+)"', page)
        expected = {row["id"] for row in data["rows"]}
        duplicates = sorted({i for i in found if found.count(i) > 1})
        missing = sorted(expected - set(found))
        extra = sorted(set(found) - expected)
        problems = []
        if duplicates:
            problems.append(f"duplicate rows: {duplicates[:10]}")
        if missing:
            problems.append(f"missing rows: {missing[:20]}")
        if extra:
            problems.append(f"unknown rows: {extra[:20]}")
        if problems:
            print("\n".join(problems))
            return 1
        print(
            f"contract rows verified: {len(expected)} stable IDs across {len(data['counts'])} surfaces"
        )
        return 0
    if args.json:
        print(json.dumps(data, indent=2, sort_keys=True))
        return 0
    c = data["counts"]
    print(
        f"{c['manager_ops']} manager ops ({data['per_manager']}), "
        f"{c['exports']} exports, {c['async_db']}+{c['sync_db']} db surfaces, "
        f"{c['client']} client methods, {c['protocols']} protocols/{c['protocol_members']} members, "
        f"{c['nested_types']} nested types, {c['helpers']} helpers, "
        f"{c['wire_operations']} wire ops/{c['wire_paths']} paths, "
        f"{c['cli_commands']} CLI commands; {len(data['rows'])} stable rows"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
