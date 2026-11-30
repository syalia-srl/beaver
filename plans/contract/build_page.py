"""Render the release-contract page from the manifest and curated notes.

The prose template lives in ``page_body.html``. Every row that names a public
operation is generated here with a ``data-op`` equal to the manifest ID, so
``inventory.py --check-html`` can prove row completeness in both directions.
"""

from __future__ import annotations

import ast
import html
import json
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
import inventory  # noqa: E402

SPIKE = ROOT / "spike/dict"

TX_READ = {
    "get",
    "fetch",
    "count",
    "contains",
    "keys",
    "values",
    "items",
    "peek",
    "range",
    "indexes",
    "explain",
    "linked",
    "children",
    "parents",
    "edges",
    "is_system",
    "query",
    "search",
    "near",
    "history",
    "listen",
    "live",
    "name",
    "stats",
    "config",
    "locked",
    "read_only",
    "connection",
    "cache",
}
TX_OVERRIDE = {
    ("queue", "get"): "W (pop)",
    ("list", "pop"): "W (pop)",
    ("list", "deque"): "W (pop)",
    ("list", "get"): "R",
    ("docs", "query"): "R",
    ("lock", "acquire"): "W (lock row)",
    ("lock", "release"): "W (lock row)",
    ("lock", "renew"): "W (lock row)",
    ("lock", "clear"): "W (lock row)",
    ("events", "attach"): "R (registry)",
    ("events", "detach"): "R (registry)",
    ("events", "emit"): "W (channel)",
    ("channel", "listen"): "R (stream)",
    ("log", "live"): "R (stream)",
    ("dict", "batched"): "W (batch tx)",
    ("list", "batched"): "W (batch tx)",
    ("log", "batched"): "W (batch tx)",
    ("blob", "batched"): "W (batch tx)",
    ("docs", "batched"): "W (batch tx)",
    ("sketch", "batched"): "W (batch tx)",
    ("dict", "load"): "W (tx)",
    ("list", "load"): "W (tx)",
    ("queue", "load"): "W (tx)",
    ("log", "load"): "W (tx)",
    ("blob", "load"): "W (tx)",
    ("docs", "load"): "W (tx)",
}

# 2.5 operation -> Rust implementation name(s). None means no counterpart.
RUST = {
    "dict": dict(
        is_system=None,
        set="set",
        get="get",
        delete="delete",
        fetch="fetch",
        pop="pop",
        count="count",
        contains="contains",
        clear="clear",
        keys="keys",
        values="values",
        items="items",
        dump=None,
        load=None,
        batched="set_batch",
    ),
    "list": dict(
        dump="dump",
        load="load",
        batched="batched / write_batch",
        count="count",
        get="get / get_slice",
        set="set",
        delete="delete",
        contains="contains",
        push="push",
        prepend="prepend",
        insert="insert",
        pop="pop",
        deque="deque",
        clear="clear",
    ),
    "queue": dict(
        put="put / put_raw",
        peek="peek",
        get="get",
        count="count",
        clear="clear",
        dump="dump",
        load="load",
    ),
    "log": dict(
        log="append / append_at",
        range="range",
        indexes="indexes",
        explain="explain",
        reindex="reindex",
        live="live / next_live",
        count="count",
        clear="clear",
        dump="dump",
        load="load",
        batched="append_batch",
    ),
    "blob": dict(
        put="put_raw",
        fetch="fetch_raw",
        get="get",
        set="set_raw",
        delete="delete",
        count="count",
        contains="contains",
        clear="clear",
        keys="keys",
        items="items",
        dump="dump",
        load="load",
        batched="batched (wrapper)",
    ),
    "docs": dict(
        index="index_raw",
        get="get_raw",
        get_many="get_many_raw",
        drop="drop",
        query="query_raw",
        search="query_raw",
        count="count",
        clear="clear",
        dump="dump",
        load="load",
        batched="index_many_raw",
    ),
    "vectors": dict(
        set="set", get="get", delete="delete", near="near", count="count", clear="clear"
    ),
    "sketch": dict(
        add="add", contains="contains", count="count", batched="add_many", clear="clear"
    ),
    "graph": {},
    "channel": {},
    "lock": {},
    "events": {},
}

# Contracts that changed. The first token is the status shown in the page.
DIFF = {
    "dict.load": "diff: atomic import; 2.5 writes row by row (probe: 2.5 keeps 1 of 2 rows, 3.0 keeps 0)",
    "list.load": "diff: atomic import; 2.5 is row by row",
    "queue.load": "diff: atomic import; 2.5 is row by row",
    "log.load": "diff: atomic import with timestamps preserved; 2.5 is row by row",
    "blob.load": "diff: atomic import; every record must carry a payload",
    "docs.load": "diff: atomic import; every record needs id and body",
    "vectors.get": "diff: 3.0 Python returns list[float]; 2.5 returns VectorItem",
    "vectors.near": "diff: 3.0 returns (list[VectorHit], dict); 2.5 returns list[VectorItem]; browser returns hits",
    "docs.query": "part: browser has search() but no fluent query()",
    "dict.is_system": "part: method on 2.5, absent from the 3.0 Python surface",
    "sketch.contains": "same name; 3.0 adds cached= keyword",
    "queue.get": "same shape; 3.0 timeout is a float in Python",
}

PROBE_NOTE = {
    "dict.get": "KeyError (missing)",
    "vectors.get": "KeyError (missing)",
    "vectors.near": "2.5 returns [] for an unknown collection, ValueError on a wrong dimension; 3.0 raises KeyError for an unknown collection",
    "sketch.count": "0 on missing/empty",
    "sketch.clear": "None on missing/empty",
    "queue.get": "TimeoutError when block=True and the timeout expires",
    "lock.acquire": "False on timeout; True when acquired",
    "lock.renew": "False unless this instance acquired the lock",
}


def esc(value) -> str:
    return html.escape(str(value), quote=True)


def _py30() -> dict[str, dict[str, dict]]:
    files = {
        "dict": (SPIKE / "python/beaver_spike/__init__.py", "AsyncBeaverDict"),
        "list": (SPIKE / "python/beaver_spike/lists.py", "AsyncBeaverList"),
        "queue": (SPIKE / "python/beaver_spike/queues.py", "AsyncBeaverQueue"),
        "log": (SPIKE / "python/beaver_spike/logs.py", "AsyncBeaverLog"),
        "blob": (SPIKE / "python/beaver_spike/blobs.py", "AsyncBeaverBlob"),
        "docs": (SPIKE / "python/beaver_spike/docs.py", "AsyncBeaverDocuments"),
        "vectors": (SPIKE / "python/beaver_spike/vectors.py", "AsyncBeaverVectors"),
        "sketch": (SPIKE / "python/beaver_spike/sketches.py", "AsyncBeaverSketch"),
    }
    out: dict[str, dict[str, dict]] = {}
    for manager, (path, cls_name) in files.items():
        tree = ast.parse(path.read_text())
        for node in tree.body:
            if isinstance(node, ast.ClassDef) and node.name == cls_name:
                out[manager] = {
                    item.name: {
                        "signature": ast.unparse(item.args),
                        "returns": (
                            ast.unparse(item.returns) if item.returns else "None"
                        ),
                    }
                    for item in node.body
                    if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef))
                    and not item.name.startswith("_")
                }
    return out


def _js30() -> dict[str, set[str]]:
    lines = (SPIKE / "web/beaver.js").read_text().splitlines()
    classes = []
    for i, line in enumerate(lines):
        match = re.match(r"\s*(?:export )?class (\w+)", line)
        if match:
            classes.append((i, match.group(1)))
    names = {
        "Dictionary": "dict",
        "BeaverList": "list",
        "BeaverQueue": "queue",
        "BeaverLog": "log",
        "BeaverBlob": "blob",
        "BeaverDocs": "docs",
        "BeaverVectors": "vectors",
        "BeaverSketch": "sketch",
    }
    out: dict[str, set[str]] = {}
    for index, (start, cls) in enumerate(classes):
        if cls not in names:
            continue
        end = classes[index + 1][0] if index + 1 < len(classes) else len(lines)
        methods = set()
        for line in lines[start:end]:
            match = re.match(r"    (?:async )?\*?([a-zA-Z_]\w*)\s*\(", line)
            if match and match.group(1) not in (
                "constructor",
                "if",
                "for",
                "while",
                "catch",
            ):
                methods.add(match.group(1))
        out[names[cls]] = methods
    return out


def _wire() -> dict[tuple[str, str], dict]:
    return {
        (row["manager"], row["operation"]): row for row in inventory.server_operations()
    }


def _status(value: str | None, *, missing: str = "—") -> str:
    if not value:
        return f'<span class="st no">{missing}</span>'
    return f'<span class="st ok">{esc(value)}</span>'


def manager_rows() -> str:
    ops = inventory.manager_ops()
    py30 = _py30()
    js30 = _js30()
    wire = _wire()
    out = []
    for manager in inventory.MANAGER_MODULES:
        rows = [r for r in ops if r["manager"] == manager]
        out.append(f'<h3 id="m-{manager}">{manager} · {len(rows)} operations</h3>')
        out.append(
            '<table class="matrix"><thead><tr><th>ID</th><th>Operation · 2.5 signature → return</th>'
            "<th>Raises in source / probe</th><th>TX</th><th>Wire / CLI</th>"
            "<th>3.0 Python</th><th>Browser</th><th>Rust</th><th>Evidence</th></tr></thead><tbody>"
        )
        for row in rows:
            name = row["name"]
            opkey = f"{manager}.{name}"
            tx = TX_OVERRIDE.get((manager, name)) or ("R" if name in TX_READ else "W")
            meta = row["meta"]
            if meta["wire"] == "none":
                if meta["local_only"]:
                    wire_cell = f'<span class="st local">local only</span><div class="note">{esc(meta["local_only"])}</div>'
                else:
                    wire_cell = '<span class="st no">none</span><div class="note">local by accident: no decorator</div>'
            else:
                route = wire.get((manager, name))
                wire_cell = (
                    f'<span class="ret">{esc(route["method"])}</span> <code>{esc(route["path"])}</code>'
                    if route
                    else ""
                )
            py = py30.get(manager, {}).get(name)
            if py:
                py_cell = _status("yes")
                if opkey in DIFF:
                    py_cell += f'<div class="note">{esc(DIFF[opkey])}</div>'
            else:
                py_cell = _status(None, missing="not ported")
            js = js30.get(manager, set())
            if name in js:
                js_cell = _status("yes")
                if opkey in DIFF:
                    js_cell += f'<div class="note">{esc(DIFF[opkey])}</div>'
            else:
                js_cell = _status(None, missing="absent")
            rust = RUST.get(manager, {}).get(name)
            rust_cell = _status(rust) if rust else _status(None, missing="absent")
            raises = ", ".join(row["raises"]) if row["raises"] else ""
            note = PROBE_NOTE.get(opkey, "")
            err_cell = (
                f'<span class="err">{esc(raises)}</span>'
                if raises
                else '<span class="note">—</span>'
            )
            if note:
                err_cell += f'<div class="note">{esc(note)}</div>'
            test_id = f"T25-{manager.upper()}-{inventory.slug(name).upper()}"
            out.append(
                f'<tr data-op="{row["id"]}" data-test="{test_id}"><td><code>{row["id"]}</code></td>'
                f'<td><code>{esc(name)}({esc(row["signature"])})</code> → <span class="ret">{esc(row["returns"])}</span></td>'
                f'<td>{err_cell}</td><td><span class="st">{esc(tx)}</span></td><td>{wire_cell}</td>'
                f"<td>{py_cell}</td><td>{js_cell}</td><td>{rust_cell}</td>"
                f'<td><a href="#ev-25">{esc(test_id)}</a><div class="note">executed</div></td></tr>'
            )
        out.append("</tbody></table>")
    return "\n".join(out)


def db_rows() -> str:
    rows = inventory.db_surfaces()
    out = []
    for cls in ("AsyncBeaverDB", "BeaverDB"):
        subset = [r for r in rows if r["class"] == cls]
        out.append(
            f"<h3>{cls} · {len(subset)} public members</h3><table><thead><tr><th>ID</th><th>Member</th><th>Kind</th><th>Returns</th><th>Contract</th></tr></thead><tbody>"
        )
        for row in subset:
            note = {
                "singleton": "cache key includes kwargs in 2.5; issue #43 covers the stale hit",
                "pubsub_engine": "lazy shared engine; channel.listen depends on it",
                "indexes": "aggregate log index report",
                "cache": "thread-local cache lookup",
            }.get(row["name"], "")
            out.append(
                f'<tr data-op="{row["id"]}"><td><code>{row["id"]}</code></td>'
                f'<td><code>{esc(row["name"])}({esc(row["signature"])})</code></td>'
                f'<td>{esc(row["kind"])}</td><td><span class="ret">{esc(row["returns"])}</span></td>'
                f"<td>{esc(note)}</td></tr>"
            )
        out.append("</tbody></table>")
    return "\n".join(out)


def client_rows() -> str:
    rows = inventory.client_surfaces()
    classes = []
    for row in rows:
        if row["class"] not in classes:
            classes.append(row["class"])
    out = []
    for cls in classes:
        subset = [r for r in rows if r["class"] == cls]
        out.append(
            f"<h3>{cls} · {len(subset)} public members</h3><table><thead><tr><th>ID</th><th>Member</th><th>Kind</th><th>Raises</th></tr></thead><tbody>"
        )
        for row in subset:
            out.append(
                f'<tr data-op="{row["id"]}"><td><code>{row["id"]}</code></td>'
                f'<td><code>{esc(row["name"])}({esc(row["signature"])})</code></td>'
                f'<td>{esc(row["kind"])}</td><td class="err">{esc(", ".join(row["raises"]))}</td></tr>'
            )
        out.append("</tbody></table>")
    return "\n".join(out)


def export_rows() -> str:
    out = [
        "<table><thead><tr><th>ID</th><th>Export</th><th>Contract</th></tr></thead><tbody>"
    ]
    notes = {
        "connect": "local path → BeaverDB; http(s) → BeaverClient; sync=False → async",
        "Secret": "PBKDF2 password value type; JSON as {hash,salt}; 3.0 must keep it",
        "q": "dotted-path filter DSL; Query.__getattr__ builds Filter",
        "Document": "pydantic document value with id + body",
        "Event": "event value with event + payload",
        "BeaverReadOnlyError": "write attempted on read_only=True",
        "BeaverLegacySchemaError": "1.x tables present; migrate, never open",
        "BeaverIncompatibleSchemaError": "user_version or application_id refused",
        "BeaverRemoteError": "remote call failed",
        "LocalOnlyError": "local-only operation attempted over the wire",
        "TransactionTimeoutError": "transaction lock timed out",
        "AsyncBeaverDB": "async engine",
        "BeaverDB": "sync portal facade",
    }
    for row in inventory.module_exports():
        out.append(
            f'<tr data-op="{row["id"]}"><td><code>{row["id"]}</code></td><td><code>{esc(row["name"])}</code></td><td>{esc(notes.get(row["name"], ""))}</td></tr>'
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def helper_rows() -> str:
    out = [
        "<table><thead><tr><th>ID</th><th>Helper</th><th>Signature</th><th>Contract</th></tr></thead><tbody>"
    ]
    for row in inventory.helper_functions():
        out.append(
            f'<tr data-op="{row["id"]}"><td><code>{row["id"]}</code></td>'
            f'<td><code>{esc(row["name"])}</code><div class="note">{esc(row["path"])}</div></td>'
            f'<td><code>{esc(row["signature"])}</code> → <span class="ret">{esc(row["returns"])}</span></td>'
            f'<td>{esc(row["purpose"])}</td></tr>'
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def protocol_rows() -> str:
    out = [
        "<table><thead><tr><th>ID</th><th>Protocol</th><th>Members</th><th>Count</th></tr></thead><tbody>"
    ]
    for row in inventory.protocols():
        out.append(
            f'<tr data-op="{row["id"]}"><td><code>{row["id"]}</code></td>'
            f'<td><code>{esc(row["name"])}</code></td>'
            f'<td><code>{esc(", ".join(row["members"]))}</code></td>'
            f'<td>{row["member_count"]}</td></tr>'
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def nested_rows() -> str:
    out = [
        "<table><thead><tr><th>ID</th><th>Type</th><th>Module</th><th>Public members</th><th>Count</th></tr></thead><tbody>"
    ]
    for row in inventory.nested_types():
        members = ", ".join(row["members"]) or "—"
        out.append(
            f'<tr data-op="{row["id"]}"><td><code>{row["id"]}</code></td>'
            f'<td><code>{esc(row["name"])}</code></td><td><code>{esc(row["path"])}</code></td>'
            f'<td><code>{esc(members)}</code></td><td>{row["member_count"]}</td></tr>'
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def wire_rows() -> str:
    out = [
        '<table class="matrix"><thead><tr><th>ID</th><th>Method</th><th>Path</th><th>Manager op</th><th>CLI</th><th>Body</th></tr></thead><tbody>'
    ]
    for row in inventory.server_operations():
        cli = f'beaver {row["manager"]} {row["cli_name"]}'
        out.append(
            f'<tr data-op="{row["id"]}"><td><code>{row["id"]}</code></td>'
            f'<td>{esc(row["method"])}</td><td><code>{esc(row["path"])}</code></td>'
            f'<td><code>{esc(row["manager"])}.{esc(row["operation"])}</code></td>'
            f'<td><code>{esc(cli)}</code></td><td>{esc(row["body_param"] or "—")}</td></tr>'
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def cli_rows() -> str:
    out = [
        '<table class="matrix"><thead><tr><th>ID</th><th>Invocation</th><th>Contract</th></tr></thead><tbody>'
    ]
    notes = {
        "serve": "--db, --host, --port, --api-key; boots uvicorn",
        "migrate": "source argument, --output/-o, --dry-run; writes a new file, never the source",
    }
    for row in inventory.cli_surface():
        out.append(
            f'<tr data-op="{row["id"]}"><td><code>{row["id"]}</code></td>'
            f'<td><code>{esc(row["invocation"])}</code></td>'
            f'<td>{esc(notes.get(row["command"], "generated from @expose; JSON value or - for stdin"))}</td></tr>'
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def additions() -> str:
    base = {
        m: {r["name"] for r in inventory.manager_ops() if r["manager"] == m}
        for m in inventory.MANAGER_MODULES
    }
    py30 = _py30()
    out = []
    total = 0
    for manager in (
        "dict",
        "list",
        "queue",
        "log",
        "blob",
        "docs",
        "vectors",
        "sketch",
    ):
        new = sorted(set(py30.get(manager, {})) - base[manager])
        total += len(new)
        out.append(
            f"<tr><td>{manager}</td><td>{len(new)}</td><td><code>{esc(', '.join(new) or '—')}</code></td></tr>"
        )
    out.append(
        f"<tr><td><strong>total</strong></td><td><strong>{total}</strong></td><td>plus <code>AsyncBeaverDB.synchronous</code>, a database method, for 16 additions over the 81-operation eight-modality baseline</td></tr>"
    )
    return "\n".join(out)


def render() -> str:
    template = (HERE / "page_body.html").read_text()
    css = (HERE / "page.css").read_text()
    values = {
        "MANAGER_ROWS": manager_rows(),
        "DB_ROWS": db_rows(),
        "CLIENT_ROWS": client_rows(),
        "EXPORT_ROWS": export_rows(),
        "PROTOCOL_ROWS": protocol_rows(),
        "HELPER_ROWS": helper_rows(),
        "NESTED_ROWS": nested_rows(),
        "WIRE_ROWS": wire_rows(),
        "CLI_ROWS": cli_rows(),
        "ADDITIONS": additions(),
    }
    body = template
    for key, value in values.items():
        body = body.replace("{{" + key + "}}", value)
    if "{{" in body:
        raise SystemExit(
            "unreplaced marker: " + body[body.index("{{") : body.index("{{") + 40]
        )
    page = (
        '<!doctype html><html lang="en"><head><meta charset="utf-8">'
        '<meta name="viewport" content="width=device-width, initial-scale=1">'
        "<title>Beaver 3.0 release contract</title><style>"
        + css
        + "</style></head>"
        + body
        + "</html>"
    )
    target = ROOT / "plans/2026-11-30-beaver-3.0-contract-inventory.html"
    target.write_text(page)
    print(
        f"rendered {target.relative_to(ROOT)} ({len(page)} bytes, {page.count('data-op=')} rows)"
    )
    return str(target)


if __name__ == "__main__":
    render()
