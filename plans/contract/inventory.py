"""Machine-readable inventory of the beaver 2.5 public Python surface.

The release contract page must not drift from the code. This module walks the
2.5 source with ``ast`` (no import, so no optional dependency is needed) and
emits stable IDs for every public operation, helper, protocol member, nested
type, inherited operation, batch scope and magic idiom. ``contract-check``
compares the page against this manifest in both directions: every manifest row
must appear once with the same source ``path:line``, test ID and status, and
every page row must name a real manifest row.

Counts are asserted here, so a silent surface change fails the check instead of
producing a plausible but incomplete page. ``--root`` lets the mutation
self-test run the whole check against an isolated copy of the tree.
"""

from __future__ import annotations

import argparse
import ast
import hashlib
import html
import json
import re
import sys
from dataclasses import dataclass, field
from pathlib import Path

import cargo_summary

ROOT = Path(__file__).resolve().parents[2]
CONTRACT = Path(__file__).resolve().parent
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
EXPECTED_BASE_OPS = 9
EXPECTED_BATCH_CLASSES = 6
EXPECTED_MAGIC = 18
EXPECTED_EXPORTS = 13
EXPECTED_ASYNC_DB = 22
EXPECTED_SYNC_DB = 13
EXPECTED_CLIENT = 60
EXPECTED_PROTOCOLS = 36
EXPECTED_PROTOCOL_MEMBERS = 240
EXPECTED_NESTED = 72
EXPECTED_HELPERS = 34
EXPECTED_CONSTANTS = 2
EXPECTED_WIRE = 33
EXPECTED_WIRE_PATHS = 29
EXPECTED_CLI = 35
EXPECTED_ROWS = 456
# The 3.0 wheel is counted from the executed probe, not from prose. The wheel
# total must reconcile with the 2.5 manifest: total = 103 - absent + new.
EXPECTED_PY30_TOTAL = 118
EXPECTED_PY30_ABSENT = 0
EXPECTED_PY30_NEW = 15
EXPECTED_PY30_PER_MANAGER = {
    "dict": 15,
    "list": 15,
    "queue": 8,
    "log": 11,
    "blob": 13,
    "docs": 11,
    "vectors": 12,
    "sketch": 12,
    "graph": 9,
    "channel": 5,
    "lock": 4,
    "events": 3,
}
# The status split is asserted, so a status change cannot silently pass.
EXPECTED_EXECUTED = 162
EXPECTED_ENUMERATED = 33
EXPECTED_PLANNED = 261

# The page's current status claims are read from the committed evidence, then
# asserted here, so a stale number in prose cannot pass as a measured result.
EVIDENCE = CONTRACT / "evidence"
EXPECTED_CARGO_LIB = {"suites": 1, "passed": 527, "failed": 0, "ignored": 1}
EXPECTED_CARGO_TESTS = {"suites": 24, "passed": 731, "failed": 0, "ignored": 26}
EXPECTED_SHARED = {"lines": 10447, "branches": 1568, "modules": 33}

# Decisions C14 and C2 partition the 52 undecorated 2.5 operations. The page
# prints these totals in prose, so they are derived and checked here too.
C14_MANAGERS = ("dict", "blob", "docs", "vectors")
C2_MANAGERS = ("graph", "channel", "lock", "events")
EXPECTED_C14 = 31
EXPECTED_C2 = 21

# Browser counts are named public methods at class-body depth. Calls such as
# ``checkAbort(signal);`` are not methods; ``getSlice`` and ``writeBatch`` are.
EXPECTED_JS_PER_MANAGER = {
    "dict": 16,
    "list": 18,
    "queue": 9,
    "log": 12,
    "blob": 14,
    "docs": 13,
    "vectors": 12,
    "sketch": 12,
}
EXPECTED_JS_TOTAL = 106
EXPECTED_JS_SYMBOL_ITERATORS = 3

# The visible reachability table is a census of the same inventory. Rust values
# are the count of 2.5 operation names that have a named Rust implementation,
# not the number of public Rust methods (that is EXPECTED_RUST above).
EXPECTED_RUST_MAPPING = {
    "dict": 13,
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

# Rust: public (bare ``pub``) functions only, in the twelve local manager
# modules scanned by ``RUST_FILES``. Scope is the nearest top-level impl block;
# cfg-gated functions are counted in their own column. The optional remote
# client (``src/client.rs``, behind the ``remote`` feature) is a separate
# transport surface and is not part of these local-module counts. ``helper``
# includes the new ``SketchOptions::is_raw``; the other columns are unchanged.
EXPECTED_RUST = {
    "manager": 176,
    "factory": 33,
    "helper": 45,
    "free": 2,
    "nested": 0,
    "total": 256,
    "cfg": 4,
}

EXECUTED_DB = {
    "cache",
    "connection",
    "read_only",
    "transaction",
    "connect",
    "close",
    "synchronous",
}
EXECUTED_HELPERS = {
    "plan_migration",
    "migrate_database",
    "format_report",
    "q",
    "create_app",
}
EXECUTED_NESTED = {"ApproximateSet"}

BATCH_SPECS = {
    "AsyncDictBatch": ("dict", "beaver/dicts.py", "set, __setitem__"),
    "AsyncListBatch": ("list", "beaver/lists.py", "push, prepend"),
    "AsyncLogBatch": ("log", "beaver/logs.py", "log"),
    "AsyncBlobBatch": ("blob", "beaver/blobs.py", "put"),
    "AsyncDocumentsBatch": ("docs", "beaver/docs.py", "index"),
    "AsyncSketchBatch": ("sketch", "beaver/sketches.py", "add"),
}

MAGIC_SPECS = [
    (
        "AsyncBeaverBase",
        "beaver/manager.py",
        ["__aenter__", "__aexit__"],
        "manager async context manager: acquire on enter, release on exit",
        "inherited by 11 managers (not AsyncBeaverLock)",
    ),
    (
        "AsyncBeaverDB",
        "beaver/core.py",
        ["__aenter__", "__aexit__"],
        "database async context manager: connect on enter, close on exit",
        "the documented `async with AsyncBeaverDB(path) as db` idiom",
    ),
    (
        "BeaverDB",
        "beaver/core.py",
        ["__enter__", "__exit__"],
        "sync facade context manager, the portal's `with` idiom",
        "the sync migration population",
    ),
    (
        "Transaction",
        "beaver/core.py",
        ["__aenter__", "__aexit__"],
        "transaction scope: commit on success, roll back on exception",
        "`async with db.transaction():`",
    ),
    (
        "AsyncBeaverDict",
        "beaver/dicts.py",
        ["__aiter__"],
        "dict async iteration over key/value pairs",
        "`async for item in db.dict(name)`",
    ),
    (
        "AsyncBeaverList",
        "beaver/lists.py",
        ["__aiter__"],
        "list async iteration over items",
        "`async for item in db.list(name)`",
    ),
    (
        "AsyncBeaverQueue",
        "beaver/queues.py",
        ["__aiter__"],
        "queue async iteration over items",
        "`async for item in db.queue(name)`",
    ),
    (
        "AsyncBeaverBlob",
        "beaver/blobs.py",
        ["__aiter__"],
        "blob async iteration over keys",
        "`async for key in db.blob(name)`",
    ),
    (
        "AsyncBeaverDocuments",
        "beaver/docs.py",
        ["__aiter__"],
        "documents async iteration over stored documents",
        "`async for doc in db.docs(name)`",
    ),
    (
        "AsyncBeaverVectors",
        "beaver/vectors.py",
        ["__aiter__"],
        "vectors async iteration over stored vectors",
        "`async for item in db.vectors(name)`",
    ),
    (
        "AsyncDictBatch",
        "beaver/dicts.py",
        ["__aenter__", "__aexit__", "__setitem__"],
        "dict batch scope: `b[key] = value` buffers, exit commits once",
        "`async with db.dict(name).batched() as b`",
    ),
    (
        "AsyncListBatch",
        "beaver/lists.py",
        ["__aenter__", "__aexit__"],
        "list batch scope: push/prepend buffer, exit commits once",
        "`async with db.list(name).batched() as b`",
    ),
    (
        "AsyncLogBatch",
        "beaver/logs.py",
        ["__aenter__", "__aexit__"],
        "log batch scope: log() buffers monotonic appends, exit commits once",
        "`async with db.log(name).batched() as b`",
    ),
    (
        "AsyncBlobBatch",
        "beaver/blobs.py",
        ["__aenter__", "__aexit__"],
        "blob batch scope: put() buffers, exit commits once",
        "`async with db.blob(name).batched() as b`",
    ),
    (
        "AsyncDocumentsBatch",
        "beaver/docs.py",
        ["__aenter__", "__aexit__"],
        "documents batch scope: index() buffers, exit writes storage/FTS/trigrams",
        "`async with db.docs(name).batched() as b`",
    ),
    (
        "AsyncSketchBatch",
        "beaver/sketches.py",
        ["__aenter__", "__aexit__"],
        "sketch batch scope: add() buffers, exit reloads, updates and saves",
        "`async with db.sketch(name).batched() as b`",
    ),
    (
        "ApproximateSet",
        "beaver/sketches.py",
        ["__contains__", "__len__"],
        "the pure-Python sketch value supports `item in s` and `len(s)`",
        "`ApproximateSet` values returned by the sketch API",
    ),
    (
        "DocumentQuery",
        "beaver/docs.py",
        ["__await__", "__aiter__"],
        "document query is awaitable and async-iterable",
        "`await db.docs(name).query().fts(...)`",
    ),
]

HELPER_PURPOSE = {
    "plan_migration": "Inspect a 1.x file read-only and report the migration plan.",
    "migrate_database": "Write a 2.x copy; the source stays read-only.",
    "format_report": "Render a MigrationReport for the CLI.",
    "create_app": "Build the FastAPI app; api_key enables bearer auth.",
    "q": "Dotted-path filter constructor for log.range and docs.search.",
    "expose": "Mark a manager method reachable from CLI, server and remote client.",
    "local_only": "Mark a method that cannot cross the wire, with a reason.",
    "cached": "Cache decorator used by the local cache layer.",
    "invalidates_cache": "Invalidate cache entries after a write.",
    "envelope_from_exception": "Convert an exception to the wire ErrorEnvelope.",
    "http_code_for": "Map an exception class to an HTTP status.",
    "raise_from_envelope": "Rebuild and raise a remote exception from an envelope.",
    "atomic": "Run a manager method under its internal lock and one transaction.",
    "read_atomic": "Run a read in a read-only transaction.",
    "emits": "Emit an event after a manager method completes.",
    "cosine": "Cosine distance helper for vectors.",
    "euclid": "Euclidean distance helper for vectors.",
    "manhattan": "Manhattan distance helper for vectors.",
    "require_security": "Raise ImportError when the security extra is absent.",
}

RETURN_NOTES = {
    ("manager", "dict", "is_system"): (
        "bool; source returns `self._name in [system names]`, probe_25 observes a bool"
    ),
    ("manager", "docs", "search"): (
        "list[ScoredDocument[T]]; source returns `await DocumentQuery.execute()`"
    ),
    (
        "manager",
        "events",
        "attach",
    ): "EventHandler; source returns the subscription handle",
    ("db", "cache"): "DummyCache; source returns `DummyCache.singleton()`",
}

PUBLIC_MODULES = sorted(
    path for path in (ROOT / "beaver").glob("*.py") if not path.name.startswith("_")
)

CTRL_JS = {
    "constructor",
    "if",
    "for",
    "while",
    "switch",
    "catch",
    "return",
    "throw",
    "await",
    "yield",
}
JS_CLASS_NAMES = {
    "Dictionary": "dict",
    "BeaverList": "list",
    "BeaverQueue": "queue",
    "BeaverLog": "log",
    "BeaverBlob": "blob",
    "BeaverDocs": "docs",
    "BeaverVectors": "vectors",
    "BeaverSketch": "sketch",
}
RUST_FILES = {
    "dict": "src/dictionary.rs",
    "list": "src/list.rs",
    "queue": "src/queue.rs",
    "log": "src/log.rs",
    "blob": "src/blob.rs",
    "docs": "src/docs.rs",
    "vectors": "src/vectors.rs",
    "sketch": "src/sketch.rs",
    "graph": "src/graph.rs",
    "channel": "src/channel.rs",
    "lock": "src/lock.rs",
    "events": "src/events.rs",
}
RUST_MANAGERS = {
    "Dictionary",
    "List",
    "Queue",
    "Log",
    "Blob",
    "Docs",
    "Vectors",
    "Sketch",
    "Graph",
    "Channel",
    "Lock",
    "Events",
}
RUST_IMPL_RE = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?impl(?:\s*<[^>]*>)?\s+"
    r"(?:(?P<trait>[\w:<>]+)\s+for\s+)?(?P<target>\w+)"
)
RUST_FN_RE = re.compile(
    r"^(?P<indent>\s*)(?P<vis>pub(?:\([^)]*\))?)\s+(?:async\s+)?(?:unsafe\s+)?"
    r"(?:const\s+)?fn\s+(?P<name>\w+)"
)


def set_root(path: str | Path) -> None:
    global ROOT, PUBLIC_MODULES
    ROOT = Path(path).resolve()
    PUBLIC_MODULES = sorted(
        p for p in (ROOT / "beaver").glob("*.py") if not p.name.startswith("_")
    )


def locked_pair() -> dict[str, str]:
    """The FastAPI/Starlette versions pinned by ``uv.lock``.

    The page and the 2.5 evidence lane both quote these, so the locked pair is
    read from the lock file instead of being hand-written in the prose.
    """
    text = (ROOT / "uv.lock").read_text()
    pair: dict[str, str] = {}
    for name in ("fastapi", "starlette"):
        match = re.search(rf'^name = "{name}"\nversion = "([^"]+)"', text, re.M)
        if not match:
            raise KeyError(f"{name} is not pinned in uv.lock")
        pair[name] = match.group(1)
    return pair


def slug(value: str) -> str:
    # Split at a lower/digit -> upper boundary, not before every capital, so an
    # acronym such as BEAVER_DB_VERSION or AsyncBeaverDB keeps its shape.
    value = re.sub(r"(?<=[a-z0-9])(?=[A-Z])", "-", value)
    return re.sub(r"[^a-z0-9]+", "-", value.lower()).strip("-")


def _args(node: ast.FunctionDef | ast.AsyncFunctionDef) -> str:
    try:
        return ast.unparse(node.args)
    except Exception:  # pragma: no cover - ast.unparse is stable on 3.12
        return "..."


def _returns(node: ast.FunctionDef | ast.AsyncFunctionDef) -> str:
    return ast.unparse(node.returns) if node.returns else "unannotated"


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
                    "end_line": getattr(item, "end_lineno", item.lineno),
                    "meta": _decorator_meta(item),
                }
            )
    return members


def _magic_members(cls: ast.ClassDef, allowed: list[str]) -> list[dict]:
    wanted = set(allowed)
    members = []
    for item in cls.body:
        if not isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
            continue
        if item.name not in wanted:
            continue
        members.append(
            {
                "name": item.name,
                "line": item.lineno,
                "end_line": getattr(item, "end_lineno", item.lineno),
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


def python30() -> dict:
    """The executed 3.0 wheel surface, read from ``probe_30.json``.

    A probe key is ``<manager>.<operation>``. The 2.5 manifest is the
    denominator: ``total == len(2.5) - absent + new``. Properties that the
    probe does not exercise (the graph ``name`` property) do not enter the
    operation count, so the wheel figure is the executed surface, not an AST
    guess.
    """
    evidence = json.loads((CONTRACT / "evidence/probe_30.json").read_text())
    wheel = set(evidence["results"])
    base = {f"{row['manager']}.{row['name']}" for row in manager_ops()}
    absent = sorted(base - wheel)
    new = sorted(wheel - base)
    per_manager = {
        manager: sum(1 for key in wheel if key.split(".", 1)[0] == manager)
        for manager in MANAGER_MODULES
    }
    result = {
        "total": len(wheel),
        "present": len(wheel & base),
        "absent": len(absent),
        "absent_ops": absent,
        "new": len(new),
        "new_ops": new,
        "new_per_manager": {
            manager: sorted(key for key in new if key.split(".", 1)[0] == manager)
            for manager in MANAGER_MODULES
        },
        "per_manager": per_manager,
    }
    assert result["total"] == EXPECTED_PY30_TOTAL, result["total"]
    assert result["absent"] == EXPECTED_PY30_ABSENT, result["absent_ops"]
    assert result["new"] == EXPECTED_PY30_NEW, result["new_ops"]
    assert per_manager == EXPECTED_PY30_PER_MANAGER, per_manager
    assert result["total"] == len(base) - result["absent"] + result["new"], result
    assert result["present"] == len(base) - result["absent"]
    return result


def base_ops() -> list[dict]:
    """The nine public operations every data manager inherits from the base."""
    cls = _class("beaver/manager.py", "AsyncBeaverBase")
    direct = {
        manager: {m["name"] for m in _public_members(_class(path, cls_name))}
        for manager, (path, cls_name) in MANAGER_MODULES.items()
    }
    rows = []
    for member in _public_members(cls):
        inherited_by = [
            manager
            for manager, (_, cls_name) in MANAGER_MODULES.items()
            if manager != "lock" and member["name"] not in direct[manager]
        ]
        rows.append(
            {
                "id": f"B3-BASE-{slug(member['name']).upper()}",
                "surface": "base",
                "class": "AsyncBeaverBase",
                "path": "beaver/manager.py",
                "inherited_by": inherited_by,
                **member,
            }
        )
    return rows


def batch_classes() -> list[dict]:
    rows = []
    for cls_name, (manager, path, methods) in BATCH_SPECS.items():
        cls = _class(path, cls_name)
        magic = _magic_members(cls, ["__aenter__", "__aexit__", "__setitem__"])
        rows.append(
            {
                "id": f"B3-BATCH-{slug(cls_name).upper()}",
                "surface": "batch",
                "name": cls_name,
                "manager": manager,
                "path": path,
                "line": cls.lineno,
                "methods": methods,
                "magic": [m["name"] for m in magic],
                "returned_by": f"{manager}.batched()",
            }
        )
    return rows


def magic_idioms() -> list[dict]:
    rows = []
    for cls_name, path, methods, purpose, used_by in MAGIC_SPECS:
        cls = _class(path, cls_name)
        found = _magic_members(cls, methods)
        if {m["name"] for m in found} != set(methods):
            raise KeyError(f"missing magic method on {cls_name}: {methods}")
        rows.append(
            {
                "id": f"B3-MAGIC-{slug(cls_name).upper()}-{slug(methods[0]).upper()}",
                "surface": "magic",
                "class": cls_name,
                "path": path,
                "line": found[0]["line"],
                "methods": methods,
                "purpose": purpose,
                "used_by": used_by,
            }
        )
    return rows


def module_exports() -> list[dict]:
    path = "beaver/__init__.py"
    tree = ast.parse((ROOT / path).read_text())
    names: list[tuple[str, int]] = []
    for node in tree.body:
        if isinstance(node, ast.Assign):
            for target in node.targets:
                if isinstance(target, ast.Name) and target.id == "__all__":
                    names = [
                        (ast.literal_eval(elt), elt.lineno) for elt in node.value.elts
                    ]
    return [
        {
            "id": f"B3-X-{slug(name).upper()}",
            "surface": "export",
            "name": name,
            "path": path,
            "line": line,
        }
        for name, line in names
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
                "line": node.lineno,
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


def _all_public_classes() -> dict[str, str]:
    found: dict[str, str] = {}
    for path in PUBLIC_MODULES:
        tree = ast.parse(path.read_text())
        for node in tree.body:
            if isinstance(node, ast.ClassDef) and not node.name.startswith("_"):
                found.setdefault(node.name, path.relative_to(ROOT).as_posix())
    return found


def _module_functions(body: list[ast.stmt]):
    """Public function definitions, including those inside an if/else extra gate."""
    for node in body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            yield node
        elif isinstance(node, ast.If):
            yield from _module_functions(node.body)
            yield from _module_functions(node.orelse)
        elif isinstance(node, ast.Try):
            yield from _module_functions(node.body)
            for handler in node.handlers:
                yield from _module_functions(handler.body)
            yield from _module_functions(node.orelse)
            yield from _module_functions(node.finalbody)


def helper_functions() -> list[dict]:
    """Every public module-level function in a public module, minus exports."""
    export_names = {row["name"] for row in module_exports()}
    allowed_exports = {"q"}
    rows = []
    seen: set[str] = set()
    for path in PUBLIC_MODULES:
        rel = path.relative_to(ROOT).as_posix()
        tree = ast.parse(path.read_text(), filename=rel)
        for node in _module_functions(tree.body):
            if node.name.startswith("_"):
                continue
            if node.name in export_names and node.name not in allowed_exports:
                continue
            if node.name in seen:
                continue
            seen.add(node.name)
            doc = ast.get_docstring(node) or ""
            purpose = HELPER_PURPOSE.get(node.name) or (
                doc.splitlines()[0] if doc else ""
            )
            rows.append(
                {
                    "id": f"B3-H-{slug(path.stem).upper()}-{slug(node.name).upper()}",
                    "surface": "helper",
                    "name": node.name,
                    "path": rel,
                    "line": node.lineno,
                    "signature": _args(node),
                    "returns": _returns(node),
                    "purpose": purpose,
                }
            )
    return rows


def public_constants() -> list[dict]:
    """File-format constants that are part of the public compatibility story."""
    wanted = {"BEAVER_DB_VERSION", "LEGACY_1X_TABLES"}
    path = "beaver/core.py"
    tree = ast.parse((ROOT / path).read_text())
    rows = []
    for node in tree.body:
        if not isinstance(node, ast.Assign):
            continue
        for target in node.targets:
            if isinstance(target, ast.Name) and target.id in wanted:
                rows.append(
                    {
                        "id": f"B3-K-{slug(target.id).upper()}",
                        "surface": "constant",
                        "name": target.id,
                        "path": path,
                        "line": node.lineno,
                        "value": ast.unparse(node.value),
                    }
                )
    return rows


def nested_types() -> list[dict]:
    """Public value types, caches, helper objects, errors and query types."""
    paths = [
        "beaver/core.py",
        "beaver/interfaces.py",
        "beaver/errors.py",
        "beaver/security.py",
        "beaver/queries.py",
        "beaver/cache.py",
        "beaver/migrate.py",
        "beaver/api.py",
        "beaver/bridge.py",
        "beaver/indexing.py",
        "beaver/server.py",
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
            magic = _magic_members(
                node,
                [
                    "__aenter__",
                    "__aexit__",
                    "__aiter__",
                    "__await__",
                    "__contains__",
                    "__len__",
                    "__enter__",
                    "__exit__",
                ],
            )
            rows.append(
                {
                    "id": f"B3-N-{slug(node.name).upper()}",
                    "surface": "nested",
                    "name": node.name,
                    "path": path,
                    "line": node.lineno,
                    "members": [m["name"] for m in members],
                    "magic": [m["name"] for m in magic],
                    "member_count": len(members),
                    "kind": "class",
                }
            )
    return rows


def wire_prefixes() -> dict[str, str]:
    """Read the router prefixes from ``create_app`` instead of guessing plurals.

    ``/sketches`` is not ``sketch`` + ``s``; the manifest must use the prefix
    the app mounts, and the route probe checks the same list against
    ``app.openapi()``.
    """
    tree = ast.parse((ROOT / "beaver/server.py").read_text())
    prefixes: dict[str, str] = {}
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call) or not isinstance(node.func, ast.Attribute):
            continue
        if node.func.attr != "include_router":
            continue
        prefix = next(
            (
                kw.value.value
                for kw in node.keywords
                if kw.arg == "prefix" and isinstance(kw.value, ast.Constant)
            ),
            None,
        )
        first = node.args[0] if node.args else None
        cls_name = None
        if (
            isinstance(first, ast.Call)
            and first.args
            and isinstance(first.args[0], ast.Name)
        ):
            cls_name = first.args[0].id
        if prefix and cls_name:
            prefixes[cls_name] = prefix
    return prefixes


def server_operations() -> list[dict]:
    prefixes = wire_prefixes()
    rows = []
    for manager, (path, cls_name) in MANAGER_MODULES.items():
        for member in _public_members(_class(path, cls_name)):
            meta = member["meta"]["wire"]
            if meta == "none" or not isinstance(meta, dict):
                continue
            if cls_name not in prefixes:
                raise KeyError(f"{cls_name} has @expose methods but no mounted router")
            rows.append(
                {
                    "id": f"B3-WIRE-{manager.upper()}-{slug(member['name']).upper()}",
                    "surface": "wire",
                    "manager": manager,
                    "operation": member["name"],
                    "method": meta.get("method"),
                    "path": path,
                    "line": member["line"],
                    "route": f"{prefixes[cls_name]}/{{name}}"
                    + (meta.get("path") or ""),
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
                "path": route["path"],
                "line": route["line"],
            }
        )
    admin = {"serve": 43, "migrate": 66}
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
                "path": "beaver/cli/main.py",
                "line": admin[name],
                "purpose": purpose,
            }
        )
    return rows


def js_surface() -> dict:
    """Named public methods at class-body depth, plus the symbol iterator idioms."""
    lines = (ROOT / "spike/dict/web/beaver.js").read_text().splitlines()
    class_re = re.compile(r"^\s*(?:export\s+)?class\s+(\w+)")
    method_re = re.compile(
        r"^\s{2,8}(?:(?:static|async|get|set)\s+)*(?:\*)?([A-Za-z_$][\w$]*)\s*\("
    )
    classes = [
        (i, m.group(1)) for i, line in enumerate(lines) if (m := class_re.match(line))
    ]
    per_manager: dict[str, list[str]] = {}
    symbols: dict[str, int] = {}
    for index, (start, cls_name) in enumerate(classes):
        if cls_name not in JS_CLASS_NAMES:
            continue
        manager = JS_CLASS_NAMES[cls_name]
        depth = 0
        inside = False
        methods: set[str] = set()
        symbols[manager] = 0
        for i in range(start, len(lines)):
            line = lines[i]
            if not inside:
                if "{" in line:
                    inside = True
                    depth = line.count("{") - line.count("}")
                continue
            if depth == 1:
                stripped = line.strip()
                if stripped.startswith("[Symbol.asyncIterator]"):
                    symbols[manager] += 1
                match = method_re.match(line)
                if (
                    match
                    and match.group(1) not in CTRL_JS
                    and not match.group(1).startswith("#")
                ):
                    candidate = ""
                    j = i
                    while j < len(lines) and j < i + 12:
                        candidate += lines[j]
                        if "{" in lines[j] or ";" in lines[j]:
                            break
                        j += 1
                    if "{" in candidate.split(";")[0]:
                        methods.add(match.group(1))
            depth += line.count("{") - line.count("}")
            if inside and depth == 0:
                break
        per_manager[manager] = sorted(methods)
    total = sum(len(v) for v in per_manager.values())
    return {
        "per_manager": {m: len(v) for m, v in per_manager.items()},
        "names": per_manager,
        "total": total,
        "symbol_iterators": sum(symbols.values()),
        "symbols": symbols,
    }


def rust_surface() -> dict:
    """Public Rust functions by scope: manager impl, factory impl, helper impl, free."""
    rows = []
    per_manager = {}
    for manager, rel in RUST_FILES.items():
        lines = (ROOT / "spike/dict" / rel).read_text().splitlines()
        depths = []
        depth = 0
        for line in lines:
            depths.append(depth)
            depth += line.count("{") - line.count("}")
        impls = []
        for i, line in enumerate(lines):
            match = RUST_IMPL_RE.match(line)
            if not match or depths[i] != 0:
                continue
            end = len(lines)
            saw_open = False
            for j in range(i, len(lines)):
                if "{" in lines[j]:
                    saw_open = True
                if saw_open and depths[j] == 0 and j > i:
                    end = j
                    break
            impls.append((i + 1, end, match.group("target"), match.group("trait")))
        per_manager[manager] = 0
        cfg = False
        for i, line in enumerate(lines):
            stripped = line.strip()
            if not stripped:
                continue
            if stripped.startswith("#"):
                if "cfg(" in stripped or "cfg_attr(" in stripped:
                    cfg = True
                continue
            if stripped.startswith("//"):
                continue
            match = RUST_FN_RE.match(line)
            if match and match.group("vis") == "pub":
                scope = "free" if depths[i] == 0 else "nested"
                target = None
                for start, end, impl_target, impl_trait in impls:
                    if start < i + 1 <= end and depths[i] == 1:
                        target = impl_target
                        if impl_target in RUST_MANAGERS:
                            scope = "manager"
                        elif impl_target in ("Database", "Session"):
                            scope = "factory"
                        else:
                            scope = "helper"
                        break
                rows.append(
                    {
                        "scope": scope,
                        "manager": manager,
                        "target": target,
                        "name": match.group("name"),
                        "cfg": cfg,
                        "line": i + 1,
                    }
                )
                if scope == "manager":
                    per_manager[manager] += 1
                cfg = False
            elif not stripped.startswith("//"):
                cfg = False
    counts = {
        scope: sum(1 for row in rows if row["scope"] == scope)
        for scope in ("manager", "factory", "helper", "free", "nested")
    }
    counts["total"] = sum(counts.values())
    counts["cfg"] = sum(1 for row in rows if row["cfg"])
    return {"per_manager": per_manager, "counts": counts, "rows": rows}


def _test_id(row: dict) -> str:
    surface = row["surface"]
    if surface == "manager":
        return f"T25-{row['manager'].upper()}-{slug(row['name']).upper()}"
    if surface == "base":
        return f"T25-BASE-{slug(row['name']).upper()}"
    if surface == "batch":
        return f"T25-BATCH-{slug(row['name']).upper()}"
    if surface == "magic":
        return (
            f"T25-MAGIC-{slug(row['class']).upper()}-{slug(row['methods'][0]).upper()}"
        )
    if surface == "export":
        return f"T25-EXPORT-{slug(row['name']).upper()}"
    if surface == "db":
        prefix = "DB" if row["class"] == "AsyncBeaverDB" else "SYNC"
        return f"T25-{prefix}-{slug(row['name']).upper()}"
    if surface == "client":
        return f"T25-CLIENT-{slug(row['class']).upper()}-{slug(row['name']).upper()}"
    if surface == "protocol":
        return f"T25-PROTO-{slug(row['name']).upper()}"
    if surface == "nested":
        return f"T25-NESTED-{slug(row['name']).upper()}"
    if surface == "helper":
        return f"T25-HELPER-{slug(Path(row['path']).stem).upper()}-{slug(row['name']).upper()}"
    if surface == "constant":
        return f"T25-CONST-{slug(row['name']).upper()}"
    if surface == "wire":
        return f"T25-WIRE-{row['manager'].upper()}-{slug(row['operation']).upper()}"
    if surface == "cli":
        return f"T25-CLI-{row['id'].removeprefix('B3-CLI-')}"
    raise KeyError(surface)


def _finalize(rows: list[dict]) -> None:
    for row in rows:
        surface = row["surface"]
        status = "planned"
        proof = "no committed per-row check yet"
        if surface == "manager":
            status, proof = "executed", "probe_25.py"
        elif surface in ("base", "batch", "magic"):
            status, proof = "executed", "probe_inherited.py"
        elif surface == "export":
            status, proof = "executed", "probe_exports.py"
        elif surface == "db":
            if row["name"] in EXECUTED_DB:
                status = "executed"
                proof = "probe_inherited.py / probe_errors.py"
        elif surface == "helper":
            if row["name"] in EXECUTED_HELPERS:
                status = "executed"
                proof = "probe_files.py / probe_25.py"
        elif surface == "nested":
            if row["name"] in EXECUTED_NESTED:
                status, proof = "executed", "probe_inherited.py"
        elif surface == "wire":
            status, proof = (
                "enumerated",
                "probe_routes.py: app.openapi() enumerates the route; "
                "no HTTP request executed",
            )
        row["test_id"] = _test_id(row)
        row["status"] = status
        row["proof"] = proof
        line = row.get("line")
        assert (
            isinstance(line, int) and line > 0
        ), f"{surface} row {row.get('id')} has no source line"
        row["source_path"] = f"{row['path']}:{line}"
        note = RETURN_NOTES.get((surface, row.get("manager"), row.get("name")))
        if note:
            row["returns_note"] = note


def build() -> dict:
    ops = manager_ops()
    per_manager = {}
    for row in ops:
        per_manager[row["manager"]] = per_manager.get(row["manager"], 0) + 1
    assert per_manager == EXPECTED_MANAGER_OPS, per_manager
    assert len(ops) == EXPECTED_TOTAL, len(ops)

    base = base_ops()
    batch = batch_classes()
    magic = magic_idioms()
    exports = module_exports()
    dbs = db_surfaces()
    clients = client_surfaces()
    protos = protocols()
    nested = nested_types()
    helpers = helper_functions()
    constants = public_constants()
    wire = server_operations()
    cli = cli_surface()
    js = js_surface()
    rust = rust_surface()
    py30 = python30()

    assert len(base) == EXPECTED_BASE_OPS, len(base)
    assert len(batch) == EXPECTED_BATCH_CLASSES, len(batch)
    assert len(magic) == EXPECTED_MAGIC, len(magic)
    assert len(exports) == EXPECTED_EXPORTS, len(exports)
    assert len([r for r in dbs if r["class"] == "AsyncBeaverDB"]) == EXPECTED_ASYNC_DB
    assert len([r for r in dbs if r["class"] == "BeaverDB"]) == EXPECTED_SYNC_DB
    assert len(clients) == EXPECTED_CLIENT, len(clients)
    assert len(protos) == EXPECTED_PROTOCOLS, len(protos)
    assert sum(r["member_count"] for r in protos) == EXPECTED_PROTOCOL_MEMBERS
    assert len(nested) == EXPECTED_NESTED, len(nested)
    assert len(helpers) == EXPECTED_HELPERS, len(helpers)
    assert len(constants) == EXPECTED_CONSTANTS, len(constants)
    assert len(wire) == EXPECTED_WIRE, len(wire)
    assert len(cli) == EXPECTED_CLI, len(cli)
    assert js["per_manager"] == EXPECTED_JS_PER_MANAGER, js["per_manager"]
    assert js["total"] == EXPECTED_JS_TOTAL, js["total"]
    assert js["symbol_iterators"] == EXPECTED_JS_SYMBOL_ITERATORS
    assert rust["counts"] == EXPECTED_RUST, rust["counts"]

    # Every public class in a public module must be represented by a row, and
    # every public class row must come from a public module. This is the guard
    # that turns an unenumerated declaration into a failing check.
    class_paths = _all_public_classes()
    represented = {
        row.get("class") or row.get("name")
        for row in ops + base + batch + magic + dbs + clients + nested + protos
        if row["surface"]
        in {"manager", "base", "batch", "magic", "db", "client", "nested", "protocol"}
    }
    missing_classes = sorted(set(class_paths) - represented)
    assert not missing_classes, f"public classes without rows: {missing_classes}"

    # Every public module-level function must be a helper row (or an export).
    export_names = {row["name"] for row in exports}
    helper_names = {row["name"] for row in helpers}
    declared_functions = set()
    for path in PUBLIC_MODULES:
        tree = ast.parse(path.read_text())
        for node in _module_functions(tree.body):
            if node.name.startswith("_"):
                continue
            if node.name in export_names and node.name != "q":
                continue
            declared_functions.add(node.name)
    missing_functions = sorted(declared_functions - helper_names)
    assert not missing_functions, f"public functions without rows: {missing_functions}"

    rows = (
        ops
        + base
        + batch
        + magic
        + exports
        + dbs
        + clients
        + protos
        + nested
        + helpers
        + constants
        + wire
        + cli
    )
    _finalize(rows)
    ids = [r["id"] for r in rows]
    assert len(ids) == len(set(ids)), "duplicate stable IDs"
    test_ids = [r["test_id"] for r in rows]
    assert len(test_ids) == len(set(test_ids)), "duplicate test IDs"
    assert len(rows) == EXPECTED_ROWS, len(rows)
    statuses = {row["status"] for row in rows}
    assert statuses <= {"executed", "enumerated", "planned"}, statuses
    executed = sum(1 for row in rows if row["status"] == "executed")
    enumerated = sum(1 for row in rows if row["status"] == "enumerated")
    planned = len(rows) - executed - enumerated
    assert executed == EXPECTED_EXECUTED, executed
    assert enumerated == EXPECTED_ENUMERATED, enumerated
    assert planned == EXPECTED_PLANNED, planned
    assert len({r["route"] for r in wire}) == EXPECTED_WIRE_PATHS
    return {
        "source": "beaver 2.5.0 public Python surface (main at the contract base)",
        "manager_total": len(ops),
        "per_manager": per_manager,
        "counts": {
            "manager_ops": len(ops),
            "base_ops": len(base),
            "batch_classes": len(batch),
            "magic": len(magic),
            "exports": len(exports),
            "async_db": len([r for r in dbs if r["class"] == "AsyncBeaverDB"]),
            "sync_db": len([r for r in dbs if r["class"] == "BeaverDB"]),
            "client": len(clients),
            "protocols": len(protos),
            "protocol_members": sum(r["member_count"] for r in protos),
            "nested_types": len(nested),
            "helpers": len(helpers),
            "constants": len(constants),
            "wire_operations": len(wire),
            "wire_paths": len({r["route"] for r in wire}),
            "cli_commands": len(cli),
            "rows": len(rows),
            "executed": executed,
            "enumerated": enumerated,
            "planned": planned,
            "js_total": js["total"],
            "js_symbol_iterators": js["symbol_iterators"],
            "js_per_manager": js["per_manager"],
            "wire_per_manager": {
                manager: sum(1 for row in wire if row["manager"] == manager)
                for manager in EXPECTED_MANAGER_OPS
            },
            "rust_mapping": EXPECTED_RUST_MAPPING,
            "rust": rust["counts"],
        },
        "js": js,
        "rust": rust,
        "python30": py30,
        "rows": rows,
    }


def _page_rows(page: str) -> list[dict]:
    rows = []
    for attrs in re.findall(r"<tr\s+([^>]*data-op=\"[^\"]+\"[^>]*)>", page):
        values = dict(re.findall(r"data-([a-z-]+)=\"([^\"]*)\"", attrs))
        values = {key: html.unescape(value) for key, value in values.items()}
        rows.append(values)
    return rows


def _reach_rows(page: str) -> dict[str, dict]:
    """The visible reachability table, keyed by its ``data-manager`` row."""
    rows = {}
    for attrs, body in re.findall(
        r'<tr\s+([^>]*data-manager="[^"]+"[^>]*)>(.*?)</tr>', page, re.S
    ):
        values = dict(re.findall(r'data-([a-z-]+)="([^"]*)"', attrs))
        cells = {}
        for label, cell in re.findall(
            r'<td[^>]*data-label="([^"]+)"[^>]*>(.*?)</td>', body, re.S
        ):
            text = re.sub(r"<[^>]+>", "", cell)
            cells[html.unescape(label)] = html.unescape(text).strip()
        values = {key: html.unescape(value) for key, value in values.items()}
        values["cells"] = cells
        rows[values.get("manager", "")] = values
    return rows


def _published_mismatches(published: dict, want: dict) -> list[str]:
    """Name the keys that differ without hashing nested dictionaries.

    The surface and wheel blocks carry ``rust`` and ``per_manager`` mappings,
    so ``set(items())`` would raise ``TypeError`` on a real drift instead of
    printing the diagnostic.
    """
    return [
        f"{key}: page={published.get(key)!r} manifest={want.get(key)!r}"
        for key in sorted(set(published) | set(want))
        if published.get(key) != want.get(key)
    ][:10]


def _totals(values: dict[str, int]) -> cargo_summary.Totals:
    return cargo_summary.Totals(
        values["suites"], values["passed"], values["failed"], values["ignored"]
    )


def _cargo_summary(
    name: str, expected: dict[str, int], *, tests_scope: bool = False
) -> dict[str, int]:
    """Validate a lane against its result lines, not only its final summary."""
    path = EVIDENCE / name
    library = None
    if tests_scope:
        library = _totals(EXPECTED_CARGO_LIB)
    try:
        cargo_summary.validate(
            path.read_text(),
            _totals(expected),
            tests_scope=tests_scope,
            library=library,
        )
    except cargo_summary.EvidenceError as error:
        raise SystemExit(f"{path}: {error}") from error
    return dict(expected)


def _shared_evidence(text: str) -> dict:
    """Validate the coverage evidence against the measured sources and sums."""
    fields: dict[str, str] = {}
    sources: dict[str, str] = {}
    modules: dict[str, tuple[int, int, int, int]] = {}
    for line in text.splitlines():
        if line.startswith("source-sha256: "):
            _, name, digest = line.split()
            sources[name] = digest
            continue
        match = re.match(
            r"^([A-Za-z0-9_.]+\.rs): combined (\d+)/(\d+) lines, "
            r"(\d+)/(\d+) branches$",
            line,
        )
        if match:
            modules[match.group(1)] = tuple(
                int(match.group(index)) for index in range(2, 6)
            )
            continue
        if ": " in line:
            key, value = line.split(": ", 1)
            fields.setdefault(key, value)
    required = ("head", "run", "job", "run_url", "modules", "pin")
    missing = [key for key in required if key not in fields]
    if missing:
        raise SystemExit(f"channel_coverage.txt is missing {missing}")
    if not re.fullmatch(r"[0-9a-f]{40}", fields["head"]):
        raise SystemExit("channel_coverage.txt head is not a 40-hex commit")
    if not fields["run"].isdigit():
        raise SystemExit("channel_coverage.txt run is not a numeric id")
    if not fields["job"].strip():
        raise SystemExit("channel_coverage.txt has no job name")
    run_url = f"/actions/runs/{fields['run']}"
    if run_url not in fields["run_url"]:
        raise SystemExit("channel_coverage.txt run URL disagrees with the id")
    job_url = fields.get("job_url")
    if job_url and not re.fullmatch(
        re.escape(fields["run_url"]) + r"/job/\d+", job_url
    ):
        raise SystemExit("channel_coverage.txt job URL disagrees with the run")
    pin = re.search(r"^pin: (\d+)/(\d+) lines, (\d+)/(\d+) branches$", text, re.M)
    if not pin:
        raise SystemExit("channel_coverage.txt has no pin")
    line_hit, line_total, branch_hit, branch_total = map(int, pin.groups())
    if line_hit != line_total or branch_hit != branch_total:
        raise SystemExit("channel_coverage.txt pin is not 100%")
    if int(fields["modules"]) != len(sources):
        raise SystemExit(
            "channel_coverage.txt module count and source digest count disagree"
        )
    if set(modules) != set(sources):
        raise SystemExit("channel_coverage.txt modules and source digests disagree")
    summed_lines = sum(item[1] for item in modules.values())
    summed_hits = sum(item[0] for item in modules.values())
    summed_branch_total = sum(item[3] for item in modules.values())
    summed_branch_hits = sum(item[2] for item in modules.values())
    if (summed_hits, summed_lines) != (line_hit, line_total):
        raise SystemExit("channel_coverage.txt per-module lines do not sum to the pin")
    if (summed_branch_hits, summed_branch_total) != (branch_hit, branch_total):
        raise SystemExit(
            "channel_coverage.txt per-module branches do not sum to the pin"
        )
    if "result: PASS" not in text or "combined misses: none" not in text:
        raise SystemExit("channel_coverage.txt does not report a clean union")
    crate = ROOT / "spike/dict/src"
    coverage_module = ROOT / "spike/dict/coverage/whole_core.py"
    if crate.is_dir() and coverage_module.is_file():
        sys.path.insert(0, str(coverage_module.parent))
        import whole_core  # noqa: PLC0415

        if set(sources) != set(whole_core.ALL_SOURCES):
            raise SystemExit(
                "channel_coverage.txt source set is not the shared-core set"
            )
        for name, digest in sources.items():
            path = crate / name
            if not path.is_file():
                raise SystemExit(f"channel_coverage.txt names a missing source {name}")
            actual = hashlib.sha256(path.read_bytes()).hexdigest()
            if actual != digest:
                raise SystemExit(
                    f"channel_coverage.txt digest for {name} does not match the tree"
                )
    return {
        "lines": line_hit,
        "branches": branch_hit,
        "modules": int(fields["modules"]),
        "head": fields["head"],
        "run": fields["run"],
        "job": fields["job"],
        "run_url": fields["run_url"],
        "job_url": job_url,
    }


def measured_evidence() -> dict:
    """Read the displayed counts from committed evidence and assert them.

    Regenerating the evidence is the only way to change these numbers. The
    page and the check both use this function, so prose cannot drift from the
    files under ``plans/contract/evidence``.
    """
    lib = _cargo_summary("cargo_lib.txt", EXPECTED_CARGO_LIB)
    tests = _cargo_summary("cargo_tests.txt", EXPECTED_CARGO_TESTS, tests_scope=True)
    tests["library_suites"] = lib["suites"]
    tests["integration_suites"] = tests["suites"] - lib["suites"]
    if lib != EXPECTED_CARGO_LIB:
        raise SystemExit(f"cargo_lib.txt is {lib}, expected {EXPECTED_CARGO_LIB}")
    measured_tests = {
        key: tests[key] for key in ("suites", "passed", "failed", "ignored")
    }
    if measured_tests != EXPECTED_CARGO_TESTS:
        raise SystemExit(
            f"cargo_tests.txt is {measured_tests}, expected {EXPECTED_CARGO_TESTS}"
        )
    shared = _shared_evidence((EVIDENCE / "channel_coverage.txt").read_text())
    pin = {key: shared[key] for key in ("lines", "branches", "modules")}
    if pin != EXPECTED_SHARED:
        raise SystemExit(f"channel_coverage.txt is {pin}, expected {EXPECTED_SHARED}")
    return {"cargo_lib": lib, "cargo_tests": tests, "shared": shared}


def decision_counts() -> dict[str, int]:
    c14 = sum(
        1 if manager == "dict" else EXPECTED_MANAGER_OPS[manager]
        for manager in C14_MANAGERS
    )
    c2 = sum(EXPECTED_MANAGER_OPS[manager] for manager in C2_MANAGERS)
    if c14 != EXPECTED_C14 or c2 != EXPECTED_C2:
        raise SystemExit(f"C14/C2 counts are {c14}/{c2}, expected 31/21")
    return {"c14": c14, "c2": c2, "total": c14 + c2}


def _row_containing(page: str, needle: str) -> str | None:
    for line in page.splitlines():
        if f'<td data-label="ID">{needle}</td>' in line:
            return line
    return None


def check_html(data: dict, page: str) -> list[str]:
    found = _page_rows(page)
    expected = {row["id"]: row for row in data["rows"]}
    duplicates = sorted(
        {
            row.get("op")
            for row in found
            if [r.get("op") for r in found].count(row.get("op")) > 1
        }
    )
    missing = sorted(set(expected) - {row.get("op") for row in found})
    extra = sorted({row.get("op") for row in found} - set(expected))
    problems = []
    displayed_ids = re.findall(r'<td data-label="ID">([^<]+)</td>', page)
    repeated_ids = sorted(
        {value for value in displayed_ids if displayed_ids.count(value) > 1}
    )
    if repeated_ids:
        problems.append(f"duplicate displayed evidence IDs: {repeated_ids}")
    if duplicates:
        problems.append(f"duplicate rows: {duplicates[:10]}")
    if missing:
        problems.append(f"missing rows: {missing[:20]}")
    if extra:
        problems.append(f"unknown rows: {extra[:20]}")
    for row in found:
        op = row.get("op")
        if op not in expected:
            continue
        want = expected[op]
        if row.get("path") != want["source_path"]:
            problems.append(
                f"{op}: data-path {row.get('path')!r} != {want['source_path']!r}"
            )
        if row.get("test") != want["test_id"]:
            problems.append(
                f"{op}: data-test {row.get('test')!r} != {want['test_id']!r}"
            )
        if row.get("status") != want["status"]:
            problems.append(
                f"{op}: data-status {row.get('status')!r} != {want['status']!r}"
            )
        if "signature" in want and row.get("sig") != want["signature"]:
            problems.append(
                f"{op}: data-sig {row.get('sig')!r} != {want['signature']!r}"
            )
    count_match = re.search(
        r'<div[^>]*id="surface-counts"[^>]*data-counts="([^"]*)"', page
    )
    if not count_match:
        problems.append("missing #surface-counts data-counts")
    else:
        try:
            published = json.loads(html.unescape(count_match.group(1)))
        except json.JSONDecodeError as exc:
            problems.append(f"surface-counts is not JSON: {exc}")
        else:
            if published != data["counts"]:
                problems.append(
                    "surface-counts differ from the manifest: "
                    f"{_published_mismatches(published, data['counts'])}"
                )
    wheel_match = re.search(
        r'<div[^>]*id="wheel-counts"[^>]*data-counts="([^"]*)"', page
    )
    if not wheel_match:
        problems.append("missing #wheel-counts data-counts")
    else:
        try:
            published = json.loads(html.unescape(wheel_match.group(1)))
        except json.JSONDecodeError as exc:
            problems.append(f"wheel-counts is not JSON: {exc}")
        else:
            wheel = data["python30"]
            want = {
                "total": wheel["total"],
                "present": wheel["present"],
                "absent": wheel["absent"],
                "new": wheel["new"],
                "per_manager": wheel["per_manager"],
                "browser": data["counts"]["js_total"],
            }
            if published != want:
                problems.append(
                    "wheel-counts differ from the manifest and probe: "
                    f"{_published_mismatches(published, want)}"
                )

    reach = _reach_rows(page)
    if not reach:
        problems.append("missing the visible reachability table rows")
    else:
        counts = data["counts"]
        py30 = data["python30"]["per_manager"]
        browser = counts["js_per_manager"]
        rust = counts["rust_mapping"]
        wire = counts["wire_per_manager"]
        for manager, async_count in data["per_manager"].items():
            row = reach.get(manager)
            if row is None:
                problems.append(f"visible reachability table is missing {manager}")
                continue
            expected = {
                "2.5 async": async_count,
                "2.5 remote": wire.get(manager, 0),
                "2.5 CLI": wire.get(manager, 0),
                "3.0 Python": py30[manager],
                "3.0 browser": browser.get(manager, 0),
                "Rust": rust[manager],
            }
            for label, count in expected.items():
                actual = row["cells"].get(label)
                if actual != str(count):
                    problems.append(
                        f"visible {manager} {label} is {actual!r}, expected {count}"
                    )
        total = reach.get("total")
        if total is None:
            problems.append("visible reachability table is missing its total row")
        else:
            expected = {
                "2.5 async": counts["manager_ops"],
                "2.5 remote": counts["wire_operations"],
                "2.5 CLI": counts["wire_operations"],
                "3.0 Python": data["python30"]["total"],
                "3.0 browser": counts["js_total"],
                "Rust": sum(rust.values()),
            }
            for label, count in expected.items():
                actual = total["cells"].get(label)
                if actual != str(count):
                    problems.append(
                        f"visible total {label} is {actual!r}, expected {count}"
                    )

    evidence = measured_evidence()
    lib = evidence["cargo_lib"]
    tests = evidence["cargo_tests"]
    shared = evidence["shared"]
    lib_text = f"{lib['passed']} passed, {lib['ignored']} ignored"
    tests_text = (
        f"{tests['suites']} suites ({tests['library_suites']} library + "
        f"{tests['integration_suites']} integration), {tests['passed']} passed, "
        f"{tests['ignored']} ignored"
    )
    for evidence_id, expected_text in (
        ("B3-E05", lib_text),
        ("B3-E06", tests_text),
    ):
        row = _row_containing(page, evidence_id)
        if row is None:
            problems.append(f"missing evidence row {evidence_id}")
        elif expected_text not in row:
            problems.append(
                f"{evidence_id} does not display {expected_text!r}: {row[-160:]!r}"
            )
    shared_text = (
        f"{shared['lines']:,}/{shared['lines']:,} lines and "
        f"{shared['branches']:,}/{shared['branches']:,} branches"
    )
    if shared_text not in page:
        problems.append(f"page does not display the shared-core pin {shared_text!r}")
    if f"{shared['modules']} modules" not in page:
        problems.append(
            f"page does not display the shared-core module count {shared['modules']}"
        )
    decisions = decision_counts()
    for decision, count in (("C14", decisions["c14"]), ("C2", decisions["c2"])):
        if f"{decision} is exactly the {count}" not in page:
            problems.append(f"page does not display {decision} = {count}")
    if f"none of the {decisions['total']} is a wire operation" not in page:
        problems.append(f"page does not display the C14+C2 total {decisions['total']}")
    return problems


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--json", action="store_true", help="print the full manifest")
    parser.add_argument(
        "--check-html", type=Path, help="verify page rows against this manifest"
    )
    parser.add_argument("--root", type=Path, help="read the source from this tree")
    args = parser.parse_args(argv)
    if args.root:
        set_root(args.root)
    data = build()
    if args.check_html:
        problems = check_html(data, args.check_html.read_text())
        if problems:
            print("\n".join(problems[:40]))
            return 1
        print(
            f"contract rows verified: {len(data['rows'])} stable IDs, "
            f"{data['counts']['executed']} executed / "
            f"{data['counts']['enumerated']} enumerated / "
            f"{data['counts']['planned']} planned, "
            "source path:line, test IDs, statuses and surface counts match"
        )
        return 0
    if args.json:
        print(json.dumps(data, indent=2, sort_keys=True))
        return 0
    c = data["counts"]
    print(
        f"{c['manager_ops']} manager ops ({data['per_manager']}), "
        f"{c['base_ops']} inherited base ops, {c['batch_classes']} batch scopes, "
        f"{c['magic']} magic idioms, {c['exports']} exports, "
        f"{c['async_db']}+{c['sync_db']} db surfaces, {c['client']} client methods, "
        f"{c['protocols']} protocols/{c['protocol_members']} members, "
        f"{c['nested_types']} nested types, {c['helpers']} helpers, "
        f"{c['constants']} constants, {c['wire_operations']} wire ops/{c['wire_paths']} paths, "
        f"{c['cli_commands']} CLI commands; {c['rows']} stable rows "
        f"({c['executed']} executed / {c['enumerated']} enumerated / "
        f"{c['planned']} planned); "
        f"browser {c['js_total']} named methods + {c['js_symbol_iterators']} symbol iterators; "
        f"Rust {c['rust']}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
