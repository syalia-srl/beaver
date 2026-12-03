"""Render the release-contract page from the manifest and curated notes.

The prose template lives in ``page_body.html``. Every row that names a public
operation is generated here with a ``data-op`` equal to the manifest ID, plus
``data-path``, ``data-test`` and ``data-status``. ``inventory.py --check-html``
proves those four attributes, and the surface counts, match the manifest.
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
import check_provenance  # noqa: E402
import inventory  # noqa: E402

SPIKE = ROOT / "spike/dict"
PORTED = (
    "dict",
    "list",
    "queue",
    "log",
    "blob",
    "docs",
    "vectors",
    "sketch",
    "graph",
    "channel",
    "lock",
    "events",
)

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
        is_system="is_system",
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
    "graph": dict(
        link="link",
        unlink="unlink",
        linked="linked",
        get="get",
        children="children",
        parents="parents",
        edges="edges",
        count="count",
        clear="clear",
    ),
    "channel": dict(
        publish="publish",
        listen="listen",
        history="history",
        clear="clear",
        count="count",
    ),
    "lock": dict(
        acquire="acquire",
        release="release",
        renew="renew",
        clear="clear",
    ),
    "events": dict(
        attach="subscribe",
        detach="close",
        emit="emit",
    ),
}

# Contracts that changed. The first token is the status shown in the page.
DIFF = {
    "dict.load": "diff: atomic import; 2.5 writes row by row (probe: 2.5 keeps 1 of 2 rows, 3.0 keeps 0)",
    "list.load": "diff: atomic import; 2.5 is row by row",
    "queue.load": "diff: atomic import; 2.5 is row by row",
    "log.load": "diff: atomic import with timestamps preserved; 2.5 is row by row",
    "blob.load": "diff: atomic import; every record must carry a payload",
    "docs.load": "diff: atomic import; every record needs id and body",
    "vectors.near": "diff: 3.0 preserves native distance and search statistics alongside the 2.5 fields",
    "sketch.contains": "same name; 3.0 adds cached= keyword",
    "graph.get": "diff: 3.0 returns metadata=None for a NULL row; 2.5 raised TypeError without a model and ValidationError with one",
    "queue.get": "same shape; 3.0 timeout is a float in Python",
}

BROWSER_OPERATION_NOTE = {
    "docs.query": "Fluent builder with independent FTS and fuzzy clauses. See D10 for the installed-runtime matrix.",
    "docs.search": "Existing options-based search, including signed pagination from #113. See D10 for the installed-runtime matrix.",
}

PROBE_NOTE = {
    "dict.get": "KeyError (missing)",
    "vectors.get": "KeyError (missing)",
    "vectors.near": "Empty hits for an unknown collection; ValueError on a wrong dimension in a populated collection",
    "sketch.count": "0 on missing/empty",
    "sketch.clear": "None on missing/empty",
    "graph.get": "KeyError (missing); 3.0 returns metadata=None for a NULL row (2.5: TypeError without a model, ValidationError with one)",
    "graph.children": "duplicates stay; empty label means no filter",
    "queue.get": "TimeoutError when block=True and the timeout expires",
    "lock.acquire": "False on timeout; True when acquired",
    "lock.renew": "False unless this instance acquired the lock",
}

DATA = inventory.build()


def esc(value) -> str:
    return html.escape(str(value), quote=True)


def attrs(row: dict) -> str:
    extra = ""
    if "signature" in row:
        extra = f' data-sig="{esc(row["signature"])}"'
    return (
        f'data-op="{esc(row["id"])}" data-path="{esc(row["source_path"])}" '
        f'data-test="{esc(row["test_id"])}" data-status="{esc(row["status"])}"'
        f"{extra}"
    )


def source(row: dict) -> str:
    return f'<code>{esc(row["path"])}:{row.get("line", 0)}</code>'


def status_tag(status: str) -> str:
    if status == "executed":
        return '<span class="tag e">E</span> executed'
    if status == "enumerated":
        return '<span class="tag n">N</span> enumerated'
    return '<span class="tag p">P</span> planned'


def evidence(row: dict) -> str:
    return (
        f'<a href="#s11"><code>{esc(row["test_id"])}</code></a>'
        f'<div class="note">{status_tag(row["status"])} · {esc(row["proof"])}</div>'
    )


def returns_cell(row: dict) -> str:
    value = row["returns"]
    cls = "ret unannotated" if value == "unannotated" else "ret"
    cell = f'<span class="{cls}">{esc(value)}</span>'
    if row.get("returns_note"):
        cell += f'<div class="note">{esc(row["returns_note"])}</div>'
    return cell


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
        "graph": (SPIKE / "python/beaver_spike/graphs.py", "AsyncBeaverGraph"),
        "channel": (SPIKE / "python/beaver_spike/channels.py", "AsyncBeaverChannel"),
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
                            ast.unparse(item.returns) if item.returns else "unannotated"
                        ),
                    }
                    for item in node.body
                    if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef))
                    and not item.name.startswith("_")
                }
    return out


def _wire() -> dict[tuple[str, str], dict]:
    return {
        (row["manager"], row["operation"]): row for row in inventory.server_operations()
    }


def _status(value: str | None, *, missing: str = "—") -> str:
    if not value:
        return f'<span class="st no">{missing}</span>'
    return f'<span class="st ok">{esc(value)}</span>'


def _rows(surface: str) -> list[dict]:
    return [row for row in DATA["rows"] if row["surface"] == surface]


def manager_rows() -> str:
    ops = _rows("manager")
    py30 = _py30()
    js30 = DATA["js"]["names"]
    wire = _wire()
    out = []
    for manager in inventory.MANAGER_MODULES:
        rows = [r for r in ops if r["manager"] == manager]
        out.append(f'<h3 id="m-{manager}">{manager} · {len(rows)} operations</h3>')
        out.append(
            '<table class="matrix"><thead><tr><th>ID / source</th><th>Operation · 2.5 signature → return</th>'
            "<th>Raises in source / probe</th><th>TX</th><th>Wire / CLI</th>"
            "<th>3.0 Python</th><th>Browser</th><th>Rust</th><th>Test ID / status</th></tr></thead><tbody>"
        )
        for row in rows:
            name = row["name"]
            opkey = f"{manager}.{name}"
            tx = TX_OVERRIDE.get((manager, name)) or ("R" if name in TX_READ else "W")
            meta = row["meta"]
            if meta["wire"] == "none":
                if meta["local_only"]:
                    wire_cell = (
                        f'<span class="st local">local only</span>'
                        f'<div class="note">{esc(meta["local_only"])}</div>'
                    )
                else:
                    if manager == "graph":
                        reason = (
                            "local by design (C2): retained and public, no 2.5 "
                            "wire route; storage in the Rust core, no browser, "
                            "server or CLI route"
                        )
                    elif manager == "channel":
                        reason = (
                            "local by design (C2): retained and public, no 2.5 "
                            "wire route; storage in the Rust core, no browser, "
                            "server or CLI route"
                        )
                    elif manager in {"lock", "events"}:
                        reason = (
                            "local by design (C2): retained and public, no 2.5 "
                            "wire route; local-only in every 3.0 lane"
                        )
                    elif manager in {"blob", "docs", "vectors"}:
                        reason = (
                            "not a 2.5 wire operation (C14): ordinary data "
                            "operation; required in all three 3.0 async clients "
                            "(Python, browser, Rust)"
                        )
                    elif name == "is_system":
                        reason = (
                            "local introspection (C14): never a 2.5 wire "
                            "operation; not an ordinary data operation"
                        )
                    else:
                        reason = "no decorator; decision missing"
                    wire_cell = (
                        '<span class="st no">none</span>'
                        f'<div class="note">{esc(reason)}</div>'
                    )
            else:
                route = wire.get((manager, name))
                wire_cell = (
                    f'<span class="ret">{esc(route["method"])}</span> '
                    f'<code>{esc(route["route"])}</code>'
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
            js = js30.get(manager, [])
            if name in js:
                js_cell = _status("yes")
                browser_note = BROWSER_OPERATION_NOTE.get(opkey, DIFF.get(opkey))
                if browser_note:
                    js_cell += f'<div class="note">{esc(browser_note)}</div>'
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
            out.append(
                f'<tr {attrs(row)}><td><code>{esc(row["id"])}</code>'
                f'<div class="note">{source(row)}</div></td>'
                f'<td><code>{esc(name)}({esc(row["signature"])})</code> → '
                f"{returns_cell(row)}</td>"
                f'<td>{err_cell}</td><td><span class="st">{esc(tx)}</span></td>'
                f"<td>{wire_cell}</td><td>{py_cell}</td><td>{js_cell}</td>"
                f"<td>{rust_cell}</td><td>{evidence(row)}</td></tr>"
            )
        out.append("</tbody></table>")
    return "\n".join(out)


def base_rows() -> str:
    out = [
        "<table><thead><tr><th>ID / source</th><th>Inherited operation</th><th>Kind</th>"
        "<th>Signature → return</th><th>Inherited by</th><th>Test ID / status</th></tr></thead><tbody>"
    ]
    for row in _rows("base"):
        out.append(
            f'<tr {attrs(row)}><td><code>{esc(row["id"])}</code>'
            f'<div class="note">{source(row)}</div></td>'
            f'<td><code>{esc(row["name"])}</code></td><td>{esc(row["kind"])}</td>'
            f'<td><code>{esc(row["signature"])}</code> → {returns_cell(row)}</td>'
            f'<td>{len(row["inherited_by"])} managers: '
            f'<code>{esc(", ".join(row["inherited_by"]))}</code></td>'
            f"<td>{evidence(row)}</td></tr>"
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def batch_rows() -> str:
    out = [
        "<table><thead><tr><th>ID / source</th><th>Batch scope</th><th>Manager</th>"
        "<th>Public methods</th><th>Magic</th><th>Returned by</th><th>Test ID / status</th></tr></thead><tbody>"
    ]
    for row in _rows("batch"):
        out.append(
            f'<tr {attrs(row)}><td><code>{esc(row["id"])}</code>'
            f'<div class="note">{source(row)}</div></td>'
            f'<td><code>{esc(row["name"])}</code></td>'
            f'<td>{esc(row["manager"])}</td><td><code>{esc(row["methods"])}</code></td>'
            f'<td><code>{esc(", ".join(row["magic"]))}</code></td>'
            f'<td><code>{esc(row["returned_by"])}</code></td>'
            f"<td>{evidence(row)}</td></tr>"
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def magic_rows() -> str:
    out = [
        "<table><thead><tr><th>ID / source</th><th>Idiom</th><th>Methods</th>"
        "<th>Why it is public</th><th>Used by</th><th>Test ID / status</th></tr></thead><tbody>"
    ]
    for row in _rows("magic"):
        out.append(
            f'<tr {attrs(row)}><td><code>{esc(row["id"])}</code>'
            f'<div class="note">{source(row)}</div></td>'
            f'<td><code>{esc(row["class"])}</code></td>'
            f'<td><code>{esc(", ".join(row["methods"]))}</code></td>'
            f'<td>{esc(row["purpose"])}</td><td>{esc(row["used_by"])}</td>'
            f"<td>{evidence(row)}</td></tr>"
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def db_rows() -> str:
    rows = _rows("db")
    out = []
    for cls in ("AsyncBeaverDB", "BeaverDB"):
        subset = [r for r in rows if r["class"] == cls]
        out.append(
            f"<h3>{cls} · {len(subset)} public members</h3><table><thead><tr>"
            "<th>ID / source</th><th>Member</th><th>Kind</th><th>Returns</th>"
            "<th>Contract</th><th>Test ID / status</th></tr></thead><tbody>"
        )
        for row in subset:
            note = {
                "singleton": "cache key includes kwargs in 2.5; issue #43 covers the stale hit",
                "pubsub_engine": "lazy shared engine; channel.listen depends on it",
                "indexes": "aggregate log index report",
                "cache": "returns `DummyCache.singleton()`; source is a stub",
            }.get(row["name"], "")
            out.append(
                f'<tr {attrs(row)}><td><code>{esc(row["id"])}</code>'
                f'<div class="note">{source(row)}</div></td>'
                f'<td><code>{esc(row["name"])}({esc(row["signature"])})</code></td>'
                f'<td>{esc(row["kind"])}</td><td>{returns_cell(row)}</td>'
                f"<td>{esc(note)}</td><td>{evidence(row)}</td></tr>"
            )
        out.append("</tbody></table>")
    return "\n".join(out)


def client_rows() -> str:
    rows = _rows("client")
    classes = []
    for row in rows:
        if row["class"] not in classes:
            classes.append(row["class"])
    out = []
    for cls in classes:
        subset = [r for r in rows if r["class"] == cls]
        out.append(
            f"<h3>{cls} · {len(subset)} public members</h3><table><thead><tr>"
            "<th>ID / source</th><th>Member</th><th>Kind</th><th>Raises</th>"
            "<th>Test ID / status</th></tr></thead><tbody>"
        )
        for row in subset:
            out.append(
                f'<tr {attrs(row)}><td><code>{esc(row["id"])}</code>'
                f'<div class="note">{source(row)}</div></td>'
                f'<td><code>{esc(row["name"])}({esc(row["signature"])})</code></td>'
                f'<td>{esc(row["kind"])}</td>'
                f'<td class="err">{esc(", ".join(row["raises"]))}</td>'
                f"<td>{evidence(row)}</td></tr>"
            )
        out.append("</tbody></table>")
    return "\n".join(out)


def export_rows() -> str:
    out = [
        "<table><thead><tr><th>ID / source</th><th>Export</th><th>Contract</th>"
        "<th>Test ID / status</th></tr></thead><tbody>"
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
    for row in _rows("export"):
        out.append(
            f'<tr {attrs(row)}><td><code>{esc(row["id"])}</code>'
            f'<div class="note">{source(row)}</div></td>'
            f'<td><code>{esc(row["name"])}</code></td>'
            f'<td>{esc(notes.get(row["name"], ""))}</td>'
            f"<td>{evidence(row)}</td></tr>"
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def helper_rows() -> str:
    out = [
        "<table><thead><tr><th>ID / source</th><th>Helper</th><th>Signature</th>"
        "<th>Contract</th><th>Test ID / status</th></tr></thead><tbody>"
    ]
    for row in _rows("helper"):
        out.append(
            f'<tr {attrs(row)}><td><code>{esc(row["id"])}</code>'
            f'<div class="note">{source(row)}</div></td>'
            f'<td><code>{esc(row["name"])}</code></td>'
            f'<td><code>{esc(row["signature"])}</code> → {returns_cell(row)}</td>'
            f"<td>{esc(row['purpose'])}</td><td>{evidence(row)}</td></tr>"
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def constant_rows() -> str:
    out = [
        "<table><thead><tr><th>ID / source</th><th>Constant</th><th>Value</th>"
        "<th>Contract</th><th>Test ID / status</th></tr></thead><tbody>"
    ]
    notes = {
        "BEAVER_DB_VERSION": "1; bumping it makes old readers refuse the file",
        "LEGACY_1X_TABLES": "the 1.x table names refused by the 2.5 and 3.0 openers",
    }
    for row in _rows("constant"):
        out.append(
            f'<tr {attrs(row)}><td><code>{esc(row["id"])}</code>'
            f'<div class="note">{source(row)}</div></td>'
            f'<td><code>{esc(row["name"])}</code></td>'
            f'<td><code>{esc(row["value"])}</code></td>'
            f'<td>{esc(notes.get(row["name"], ""))}</td>'
            f"<td>{evidence(row)}</td></tr>"
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def protocol_rows() -> str:
    out = [
        "<table><thead><tr><th>ID / source</th><th>Protocol</th><th>Members</th>"
        "<th>Count</th><th>Test ID / status</th></tr></thead><tbody>"
    ]
    for row in _rows("protocol"):
        out.append(
            f'<tr {attrs(row)}><td><code>{esc(row["id"])}</code>'
            f'<div class="note">{source(row)}</div></td>'
            f'<td><code>{esc(row["name"])}</code></td>'
            f'<td><code>{esc(", ".join(row["members"]))}</code></td>'
            f'<td>{row["member_count"]}</td><td>{evidence(row)}</td></tr>'
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def nested_rows() -> str:
    out = [
        "<table><thead><tr><th>ID / source</th><th>Type</th><th>Module</th>"
        "<th>Public members</th><th>Magic</th><th>Count</th>"
        "<th>Test ID / status</th></tr></thead><tbody>"
    ]
    for row in _rows("nested"):
        members = ", ".join(row["members"]) or "—"
        magic = ", ".join(row["magic"]) or "—"
        out.append(
            f'<tr {attrs(row)}><td><code>{esc(row["id"])}</code>'
            f'<div class="note">{source(row)}</div></td>'
            f'<td><code>{esc(row["name"])}</code></td>'
            f'<td><code>{esc(row["path"])}</code></td>'
            f"<td><code>{esc(members)}</code></td>"
            f'<td><code>{esc(magic)}</code></td><td>{row["member_count"]}</td>'
            f"<td>{evidence(row)}</td></tr>"
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def wire_rows() -> str:
    out = [
        '<table class="matrix"><thead><tr><th>ID / source</th><th>Method</th>'
        "<th>Path</th><th>Manager op</th><th>CLI</th><th>Body</th>"
        "<th>Test ID / status</th></tr></thead><tbody>"
    ]
    for row in _rows("wire"):
        cli = f'beaver {row["manager"]} {row["cli_name"]}'
        out.append(
            f'<tr {attrs(row)}><td><code>{esc(row["id"])}</code>'
            f'<div class="note">{source(row)}</div></td>'
            f'<td>{esc(row["method"])}</td><td><code>{esc(row["route"])}</code></td>'
            f'<td><code>{esc(row["manager"])}.{esc(row["operation"])}</code></td>'
            f'<td><code>{esc(cli)}</code></td><td>{esc(row["body_param"] or "—")}</td>'
            f"<td>{evidence(row)}</td></tr>"
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def cli_rows() -> str:
    out = [
        '<table class="matrix"><thead><tr><th>ID / source</th><th>Invocation</th>'
        "<th>Contract</th><th>Test ID / status</th></tr></thead><tbody>"
    ]
    notes = {
        "serve": "--db, --host, --port, --api-key; boots uvicorn",
        "migrate": "source argument, --output/-o, --dry-run; writes a new file, never the source",
    }
    for row in _rows("cli"):
        out.append(
            f'<tr {attrs(row)}><td><code>{esc(row["id"])}</code>'
            f'<div class="note">{source(row)}</div></td>'
            f'<td><code>{esc(row["invocation"])}</code></td>'
            f'<td>{esc(notes.get(row["command"], "generated from @expose; JSON value or - for stdin"))}</td>'
            f"<td>{evidence(row)}</td></tr>"
        )
    out.append("</tbody></table>")
    return "\n".join(out)


def _identity() -> dict[str, str]:
    path = HERE / "evidence/head_run_identity.txt"
    if not path.is_file():
        raise SystemExit(f"missing {path}")
    found = {}
    for line in path.read_text().splitlines():
        if "=" in line:
            key, value = line.split("=", 1)
            found[key.strip()] = value.strip()
    return found


def _link(server: str, repository: str, label: str, tail: str) -> str:
    return f'<a href="{server}/{repository}/{tail}">{label}</a>'


def _pytest30() -> dict:
    """The wheel suite's own summary: tests and the adapter coverage total."""
    text = (HERE / "evidence/pytest30.txt").read_text()
    tests = re.search(r"(\d+) passed", text)
    skipped = re.search(r"(\d+) skipped", text)
    total = re.search(r"^TOTAL\s+(\d+)\s+(\d+)\s+(\d+)%", text, re.MULTILINE)
    if not tests or not total:
        raise SystemExit("pytest30.txt has no test or TOTAL summary")
    statements, missed, _ = (int(value) for value in total.groups())
    return {
        "tests": int(tests.group(1)),
        "skipped": int(skipped.group(1)) if skipped else 0,
        "statements": statements,
        "missed": missed,
        "percent": f"{100 * (statements - missed) / statements:.2f}%",
    }


def additions() -> str:
    new = DATA["python30"]["new_per_manager"]
    out = []
    total = 0
    for manager in PORTED:
        names = new.get(manager, [])
        if not names:
            continue
        total += len(names)
        out.append(
            f"<tr><td>{manager}</td><td>{len(names)}</td>"
            f"<td><code>{esc(', '.join(names) or '—')}</code></td></tr>"
        )
    baseline = sum(DATA["per_manager"][manager] for manager in PORTED)
    out.append(
        f"<tr><td><strong>total</strong></td><td><strong>{total}</strong></td>"
        f"<td>{total} manager additions over the {baseline}-operation ten-modality "
        "baseline; the ten-modality additions give "
        f"{baseline + total} wheel operations</td></tr>"
    )
    return "\n".join(out)


def rust_mapping_counts() -> dict[str, int]:
    """Count the 2.5 operation names that have a named Rust counterpart."""
    return {
        manager: sum(1 for target in RUST.get(manager, {}).values() if target)
        for manager in inventory.EXPECTED_MANAGER_OPS
    }


def reach_rows() -> str:
    """Render the visible reachability census from the checked inventory."""
    counts = DATA["counts"]
    py30 = DATA["python30"]["per_manager"]
    browser = counts["js_per_manager"]
    wire = counts["wire_per_manager"]
    rust = rust_mapping_counts()
    assert rust == inventory.EXPECTED_RUST_MAPPING, rust
    out = []
    for manager in inventory.EXPECTED_MANAGER_OPS:
        out.append(
            f'<tr data-manager="{manager}">'
            f'<td data-label="Manager">{manager}</td>'
            f'<td data-label="2.5 async">{DATA["per_manager"][manager]}</td>'
            f'<td data-label="2.5 sync">bridged</td>'
            f'<td data-label="2.5 remote">{wire.get(manager, 0)}</td>'
            f'<td data-label="2.5 CLI">{wire.get(manager, 0)}</td>'
            f'<td data-label="3.0 Python">{py30[manager]}</td>'
            f'<td data-label="3.0 browser">{browser.get(manager, 0)}</td>'
            f'<td data-label="Rust">{rust[manager]}</td></tr>'
        )
    out.append(
        '<tr data-manager="total">'
        '<td data-label="Manager"><strong>total</strong></td>'
        f'<td data-label="2.5 async"><strong>{counts["manager_ops"]}</strong></td>'
        '<td data-label="2.5 sync">all calls</td>'
        f'<td data-label="2.5 remote"><strong>{counts["wire_operations"]}</strong></td>'
        f'<td data-label="2.5 CLI"><strong>{counts["wire_operations"]}</strong></td>'
        f'<td data-label="3.0 Python"><strong>{DATA["python30"]["total"]}</strong></td>'
        f'<td data-label="3.0 browser"><strong>{counts["js_total"]}</strong></td>'
        f'<td data-label="Rust"><strong>{sum(rust.values())}</strong></td></tr>'
    )
    return "\n".join(out)


def group_rows() -> str:
    """Render C14's 31 and C2's 21 from the actual client mappings.

    Deriving the clients cell from the same mappings the matrix uses makes
    prose drift fail while the page is built, not after a reviewer reads it.
    """
    py30 = DATA["python30"]["per_manager"]
    browser = DATA["counts"]["js_per_manager"]
    wire = DATA["counts"]["wire_per_manager"]
    rust = rust_mapping_counts()
    per_manager = DATA["per_manager"]
    c14 = 1 + per_manager["blob"] + per_manager["docs"] + per_manager["vectors"]
    c2 = (
        per_manager["graph"]
        + per_manager["channel"]
        + per_manager["lock"]
        + per_manager["events"]
    )
    assert c14 == 31, c14
    assert c2 == 21, c2
    assert rust["events"] == 3 and py30["events"] == 3 and browser.get("events", 0) == 0
    assert wire["events"] == 0
    for manager in ("graph", "channel", "lock"):
        assert py30[manager] > 0 and rust[manager] > 0, manager
        assert browser.get(manager, 0) == 0 and wire[manager] == 0, manager
    rows = [
        (
            "<code>dict.is_system</code>",
            1,
            "Python required; Rust predicate; no browser method",
            "local introspection; one list in the Rust core (C4)",
        ),
        (
            "Blob",
            per_manager["blob"],
            "Python, browser and Rust required",
            "ordinary data operation (C14)",
        ),
        (
            "Documents",
            per_manager["docs"],
            "Python, browser and Rust required",
            "ordinary data operation (C14)",
        ),
        (
            "Vectors",
            per_manager["vectors"],
            "Python, browser and Rust required",
            "ordinary data operation (C14); <code>near</code>/<code>stats</code> shapes are <code>diff</code>",
        ),
        (
            "Graph",
            per_manager["graph"],
            "Python and Rust storage; no browser, server or CLI",
            "process-local (C2); storage ported",
        ),
        (
            "Channel",
            per_manager["channel"],
            "Python and Rust local only; no browser, server or CLI",
            "process-local (C2)",
        ),
        (
            "Lock",
            per_manager["lock"],
            "Python and Rust local only; no browser, server or CLI",
            "process-local (C2)",
        ),
        (
            "Events",
            per_manager["events"],
            "Python and Rust local only; no browser, server or CLI",
            "process-local (C2)",
        ),
    ]
    out = [
        f'<tr><td data-label="Group">{name}</td>'
        f'<td data-label="Operations">{count}</td>'
        '<td data-label="2.5 wire">no route (never exposed)</td>'
        f'<td data-label="Clients">{clients}</td>'
        f'<td data-label="Decision">{decision}</td></tr>'
        for name, count, clients, decision in rows
    ]
    out.append(
        '<tr><td data-label="Group"><strong>total</strong></td>'
        f'<td data-label="Operations"><strong>{c14 + c2}</strong></td>'
        '<td data-label="2.5 wire">0 routes</td>'
        '<td data-label="Clients">31 data/introspection + 21 local-only</td>'
        '<td data-label="Decision">C14 31 + C2 21</td></tr>'
    )
    return "\n".join(out)


def page_text() -> str:
    provenance_errors = check_provenance.check(HERE / "evidence")
    if provenance_errors:
        raise SystemExit(
            "the page's provenance inputs disagree: " + "; ".join(provenance_errors)
        )
    template = (HERE / "page_body.html").read_text()
    css = (HERE / "page.css").read_text()
    counts = DATA["counts"]
    py30 = DATA["python30"]
    tests = _pytest30()
    baseline = sum(DATA["per_manager"][manager] for manager in PORTED)
    net = py30["total"] - counts["manager_ops"]
    wheel = {
        "total": py30["total"],
        "present": py30["present"],
        "absent": py30["absent"],
        "new": py30["new"],
        "per_manager": py30["per_manager"],
        "browser": counts["js_total"],
    }
    assert py30["total"] == counts["manager_ops"] - py30["absent"] + py30["new"]
    assert not py30["absent_ops"]
    assert py30["per_manager"]["dict"] == 15
    lock = inventory.locked_pair()
    evidence = inventory.measured_evidence()
    decisions = inventory.decision_counts()
    lib = evidence["cargo_lib"]
    tests_run = evidence["cargo_tests"]
    shared = evidence["shared"]
    identity = _identity()
    full = re.search(r"(\d+) passed", (HERE / "evidence/pytest30_full.txt").read_text())
    if not full:
        raise SystemExit("pytest30_full.txt has no passed count")
    comparison = (HERE / "evidence/wheel_payload_comparison.txt").read_text()
    fault_sha = re.search(r"^right sha256: ([0-9a-f]{64})$", comparison, re.M)
    payload = re.search(
        r"^payload members byte-identical: (\d+/\d+)$", comparison, re.M
    )
    if not fault_sha or not payload:
        raise SystemExit(
            "wheel_payload_comparison.txt has no fault hash or payload count"
        )
    server = identity["server"]
    repository = identity["repository"]

    def run_link(run: str, job: str) -> str:
        if job.isdecimal():
            return _link(server, repository, run, f"actions/runs/{run}/job/{job}")
        return _link(server, repository, run, f"actions/runs/{run}") + f" ({job})"

    coverage_url = html.escape(shared["job_url"] or shared["run_url"], quote=True)
    coverage_link = f'<a href="{coverage_url}">run {shared["run"]}</a>'

    values = {
        "MANAGER_ROWS": manager_rows(),
        "BASE_ROWS": base_rows(),
        "BATCH_ROWS": batch_rows(),
        "MAGIC_ROWS": magic_rows(),
        "DB_ROWS": db_rows(),
        "CLIENT_ROWS": client_rows(),
        "EXPORT_ROWS": export_rows(),
        "PROTOCOL_ROWS": protocol_rows(),
        "HELPER_ROWS": helper_rows(),
        "CONSTANT_ROWS": constant_rows(),
        "NESTED_ROWS": nested_rows(),
        "WIRE_ROWS": wire_rows(),
        "CLI_ROWS": cli_rows(),
        "ADDITIONS": additions(),
        "REACH_ROWS": reach_rows(),
        "GROUP_ROWS": group_rows(),
        "SURFACE_COUNTS": html.escape(json.dumps(counts, sort_keys=True), quote=True),
        "ROW_COUNT": str(counts["rows"]),
        "EXECUTED_COUNT": str(counts["executed"]),
        "ENUMERATED_COUNT": str(counts["enumerated"]),
        "PLANNED_COUNT": str(counts["planned"]),
        "MANAGER_COUNT": str(counts["manager_ops"]),
        "BASE_COUNT": str(counts["base_ops"]),
        "BATCH_COUNT": str(counts["batch_classes"]),
        "MAGIC_COUNT": str(counts["magic"]),
        "NESTED_COUNT": str(counts["nested_types"]),
        "HELPER_COUNT": str(counts["helpers"]),
        "CONSTANT_COUNT": str(counts["constants"]),
        "CLIENT_COUNT": str(counts["client"]),
        "PROTOCOL_COUNT": str(counts["protocols"]),
        "PROTOCOL_MEMBERS": str(counts["protocol_members"]),
        "WIRE_COUNT": str(counts["wire_operations"]),
        "WIRE_PATHS": str(counts["wire_paths"]),
        "CLI_COUNT": str(counts["cli_commands"]),
        "JS_TOTAL": str(counts["js_total"]),
        "JS_SYMBOL": str(counts["js_symbol_iterators"]),
        "RUST_MANAGER": str(counts["rust"]["manager"]),
        "RUST_FACTORY": str(counts["rust"]["factory"]),
        "RUST_HELPER": str(counts["rust"]["helper"]),
        "RUST_FREE": str(counts["rust"]["free"]),
        "RUST_TOTAL": str(counts["rust"]["total"]),
        "RUST_CFG": str(counts["rust"]["cfg"]),
        "RUST_MAPPING_TOTAL": str(sum(inventory.EXPECTED_RUST_MAPPING.values())),
        "PY30_TOTAL": str(py30["total"]),
        "PY30_PRESENT": str(py30["present"]),
        "PY30_ABSENT": str(py30["absent"]),
        "PY30_NEW": str(py30["new"]),
        "PY30_NET": f"{net:+d}",
        "PY30_BASELINE": str(baseline),
        "PY30_PER_MANAGER": "/".join(str(py30["per_manager"][m]) for m in PORTED),
        "PY30_TESTS": str(tests["tests"]),
        "PY30_SKIPS": str(tests["skipped"]),
        "WHEEL_SKIPS": identity.get("wheel_selected_skipped", "?"),
        "FULL_SKIPS": identity.get("wheel_full_skipped", "?"),
        "FAULT_N": identity.get("fault_passed", "?"),
        "FAULT_SKIPS": identity.get("fault_skipped", "?"),
        "CLEAN_N": identity.get("clean_wheel_selected_passed", "?"),
        "CLEAN_SKIPS": identity.get("clean_wheel_selected_skipped", "?"),
        "PY30_STATEMENTS": f"{tests['statements']:,}",
        "PY30_MISSED": str(tests["missed"]),
        "PY30_PERCENT": tests["percent"],
        "WHEEL_COUNTS": html.escape(json.dumps(wheel, sort_keys=True), quote=True),
        "CARGO_LIB_RESULT": f"{lib['passed']} passed, {lib['ignored']} ignored",
        "CARGO_TESTS_RESULT": (
            f"{tests_run['suites']} suites ({tests_run['library_suites']} library "
            f"+ {tests_run['integration_suites']} integration), "
            f"{tests_run['passed']} passed, {tests_run['ignored']} ignored"
        ),
        "LIB": f"{lib['passed']} passed, {lib['ignored']} ignored",
        "TESTS": (
            f"{tests_run['suites']} suites ({tests_run['library_suites']} library "
            f"+ {tests_run['integration_suites']} integration), "
            f"{tests_run['passed']} passed, {tests_run['ignored']} ignored"
        ),
        "PIN": f"{shared['lines']:,}/{shared['lines']:,} lines and "
        f"{shared['branches']:,}/{shared['branches']:,} branches",
        "MODULES": str(shared["modules"]),
        "SHARED_LINES": f"{shared['lines']:,}/{shared['lines']:,}",
        "SHARED_BRANCHES": f"{shared['branches']:,}/{shared['branches']:,}",
        "SHARED_MODULES": str(shared["modules"]),
        "C14_COUNT": str(decisions["c14"]),
        "C2_COUNT": str(decisions["c2"]),
        "UNDECORATED_COUNT": str(decisions["total"]),
        "LOCK_FASTAPI": lock["fastapi"],
        "LOCK_STARLETTE": lock["starlette"],
        "HEAD": _link(
            server, repository, identity["head"][:8], f"commit/{identity['head']}"
        ),
        "RUST_HEAD": identity.get("rust_head", identity["head"]),
        "RUST_RUN": run_link(identity["rust_run"], identity["rust_job"]),
        "WHEEL_RUN": run_link(identity["wheel_run"], identity["wheel_job"]),
        "COV_RUN": coverage_link,
        "RED_RUST_RUN": run_link(identity["red_rust_run"], identity["red_rust_job"]),
        "RED_WHEEL_RUN": run_link(identity["red_wheel_run"], identity["red_wheel_job"]),
        "WHEEL_N": str(identity["wheel_passed"]),
        "FULL_N": str(identity["wheel_full_passed"]),
        "WHEEL_NAME": identity["wheel_name"],
        "WHEEL_SHA": identity["wheel_sha256"],
        "WHEEL_FAULT_SHA": fault_sha.group(1),
        "PAYLOAD_MATCH": payload.group(1),
        "SHARED_PIN": f"{shared['lines']:,}/{shared['lines']:,} lines and "
        f"{shared['branches']:,}/{shared['branches']:,} branches",
        "SHARED_HEAD": shared["head"],
        "SHARED_RUN": coverage_link,
    }
    body = template
    for key, value in values.items():
        body = body.replace("{{" + key + "}}", value)
        body = body.replace("__" + key + "__", value)
    if "{{" in body:
        raise SystemExit(
            "unreplaced marker: " + body[body.index("{{") : body.index("{{") + 40]
        )
    leftover = re.search(r"__[A-Z0-9_]+__", body)
    if leftover:
        raise SystemExit(f"unreplaced marker: {leftover.group(0)}")
    page = (
        '<!doctype html><html lang="en"><head><meta charset="utf-8">'
        '<meta name="viewport" content="width=device-width, initial-scale=1">'
        "<title>Beaver 3.0 release contract</title><style>"
        + css
        + "</style></head>"
        + body
        + "</html>"
    )
    return page


def target_path() -> Path:
    return ROOT / "plans/2026-11-30-beaver-3.0-contract-inventory.html"


def render() -> str:
    target = target_path()
    page = page_text()
    target.write_text(page)
    print(
        f"rendered {target.relative_to(ROOT)} ({len(page)} bytes, "
        f"{page.count('data-op=')} rows)"
    )
    return str(target)


def check(path: Path) -> int:
    """Refuse a page that is not an exact rebuild from the template."""
    actual = path.read_text()
    expected = page_text()
    if actual == expected:
        print(f"page rebuild matches: {path.name} ({len(actual)} bytes)")
        return 0
    actual_lines = actual.splitlines()
    expected_lines = expected.splitlines()
    for index, (seen, want) in enumerate(zip(actual_lines, expected_lines), 1):
        if seen != want:
            print(
                f"page rebuild mismatch at line {index}: "
                f"page={seen[:160]!r} rebuilt={want[:160]!r}"
            )
            break
    else:
        print(
            "page rebuild mismatch: "
            f"page has {len(actual_lines)} lines, rebuilt has {len(expected_lines)}"
        )
    return 1


if __name__ == "__main__":
    import argparse

    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--check", type=Path, metavar="PAGE", help="verify PAGE is an exact rebuild"
    )
    args = parser.parse_args()
    if args.check:
        sys.exit(check(args.check))
    render()
