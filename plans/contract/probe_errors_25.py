"""Observed 2.5 return and error shapes, including non-atomic load."""

from __future__ import annotations

import argparse
import asyncio
import io
import json
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
from beaver import AsyncBeaverDB, Secret  # noqa: E402


async def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    out: dict = {}
    with tempfile.TemporaryDirectory() as tmp:
        db = await AsyncBeaverDB(str(Path(tmp) / "probe.db")).connect()
        try:
            payload = {
                "metadata": {"type": "Dict", "name": "d"},
                "items": [{"key": "a", "value": 1}, {"key": "b"}],
            }
            try:
                await db.dict("d").load(io.StringIO(json.dumps(payload)))
                out["load"] = {"error": None}
            except Exception as exc:
                out["load"] = {
                    "error": f"{type(exc).__name__}: {exc}",
                    "count_after": await db.dict("d").count(),
                    "first_row": await db.dict("d").fetch("a", None),
                }
            loads = {}
            cases = {
                "list": (db.list("l2"), "jsonl", "1\nnot-json\n", db.list("l2").count),
                "queue": (
                    db.queue("q2"),
                    "json",
                    json.dumps(
                        {"items": [{"priority": 1, "data": 1}, {"priority": 2}]}
                    ),
                    db.queue("q2").count,
                ),
                "log": (
                    db.log("g2"),
                    "json",
                    json.dumps(
                        {"items": [{"timestamp": 1, "data": 1}, {"timestamp": 2}]}
                    ),
                    db.log("g2").count,
                ),
                "blob": (
                    db.blob("b2"),
                    "json",
                    json.dumps(
                        {"items": [{"key": "a", "payload": "YWJj"}, {"key": "b"}]}
                    ),
                    db.blob("b2").count,
                ),
                "docs": (
                    db.docs("d2"),
                    "json",
                    json.dumps({"items": [{"id": "1", "body": {"t": 1}}, {"id": "2"}]}),
                    db.docs("d2").count,
                ),
            }
            for label, (manager, fmt, text, count) in cases.items():
                try:
                    await manager.load(io.StringIO(text), format=fmt)
                    loads[label] = {"error": None, "count_after": await count()}
                except Exception as exc:
                    loads[label] = {
                        "error": f"{type(exc).__name__}: {exc}",
                        "count_after": await count(),
                    }
            out["loads"] = loads

            for label, awaitable in (
                ("dict_get_missing", db.dict("d").get("nope")),
                ("vectors_near_unknown", db.vectors("never").near([1.0, 0.0], k=1)),
                ("sketch_count_missing", db.sketch("none").count()),
                ("sketch_clear_missing", db.sketch("none").clear()),
            ):
                try:
                    value = await awaitable
                    out[label] = {"ok": True, "value": value}
                except Exception as exc:
                    out[label] = {"ok": False, "error": f"{type(exc).__name__}: {exc}"}
            await db.vectors("v").set("a", [1.0, 0.0])
            try:
                await db.vectors("v").near([1.0, 0.0, 0.0], k=1)
                out["vectors_near_wrong_dim"] = {"ok": True}
            except Exception as exc:
                out["vectors_near_wrong_dim"] = {
                    "ok": False,
                    "error": f"{type(exc).__name__}: {exc}",
                }
            out["synchronous"] = hasattr(db, "synchronous")
            secret = Secret("correct horse battery staple")
            out["secret"] = {
                "fields": sorted(secret.model_dump()),
                "matches_string": secret == "correct horse battery staple",
                "rejects_other": not (secret == "wrong"),
                "str": str(secret),
            }
        finally:
            await db.close()
    text = json.dumps(out, indent=1, sort_keys=True)
    if args.json:
        args.json.write_text(text + "\n")
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(asyncio.run(main()))
