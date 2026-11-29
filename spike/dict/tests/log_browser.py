"""Exercise the browser time-log client in Chromium beyond the exchange matrix.

The matrix moves dumps and SQLite images between clients; this checks the
browser-only surface: batched appends, declared field indexes, explain,
selective reads and the live cursor.
"""

import asyncio
import json
import os
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread

from playwright.async_api import async_playwright

ROOT = Path(__file__).resolve().parents[1]


async def run():
    handler = partial(SimpleHTTPRequestHandler, directory=ROOT)
    server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
    Thread(target=server.serve_forever, daemon=True).start()
    try:
        async with async_playwright() as pw:
            browser = await pw.chromium.launch(executable_path=os.getenv("CHROMIUM"))
            try:
                page = await browser.new_page()
                await page.goto(f"http://127.0.0.1:{server.server_port}")
                result = await asyncio.wait_for(
                    page.evaluate(
                        """path => new Promise((resolve, reject) => {
                    const w = new Worker('/tests/log_ops_worker.js', {type: 'module'});
                    w.onmessage = e => {w.terminate(); resolve(e.data);};
                    w.onerror = e => {w.terminate(); reject(Error(e.message));};
                    w.postMessage({path});
                })""",
                        "/log-ops.db",
                    ),
                    timeout=60,
                )
            finally:
                await browser.close()
    finally:
        server.shutdown()
    if "error" in result:
        raise AssertionError(result["error"])
    return result


def verify(result):
    assert result["count"] == 3, result
    assert result["rebuilt"] == 3, result
    assert [
        (row["field"], row["complete"], row["rows"]) for row in result["indexes"]
    ] == [
        ("actor", True, 3),
        ("duration", True, 3),
    ], result[
        "indexes"
    ]
    plan = result["plan"]
    assert plan["indexed"] == ["actor"] and plan["scanned"] == [], plan
    rows = result["rows"]
    assert [(row["data"]["duration"]) for row in rows] == [2000, 900], rows
    envelope = result["envelope"]
    assert envelope["metadata"] == {
        "type": "Log",
        "name": "audit",
        "count": 3,
    }, envelope
    assert [row["data"]["actor"] for row in result["copied"]] == [
        "reader",
        "reader",
        "writer",
    ], result["copied"]
    entry = result["next"]
    assert entry is not None and entry["data"]["actor"] == "live", entry
    return 3


if __name__ == "__main__":
    checked = verify(asyncio.run(run()))
    print(
        f"browser log client: {checked} entries, indexes, plan and live cursor passed"
    )
