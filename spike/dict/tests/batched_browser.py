"""Exercise the browser batch callbacks for blobs, documents and sketches.

The 2.5 ``.batched()`` scope reached every manager; the 3.0 browser binding
had it only for dict, list and log. This checks the three that were missing
and that a callback that raises writes nothing.
"""

import asyncio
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
                    const w = new Worker('/tests/batched_worker.js', {type: 'module'});
                    w.onmessage = e => {w.terminate(); resolve(e.data);};
                    w.onerror = e => {w.terminate(); reject(Error(e.message));};
                    w.postMessage({path});
                })""",
                        "/batched-ops.db",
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
    checks = [
        (result["blobCount"], 2),
        (result["blobData"], [1, 2, 3]),
        (result["blobMetadata"], {"kind": "a"}),
        (result["docCount"], 2),
        (result["docTitle"], "alpha"),
        (result["seenHits"], [True, True, False]),
        (result["stopped"], "stop"),
        (result["discardedHits"], False),
    ]
    for actual, expected in checks:
        assert actual == expected, (actual, expected, result)
    return len(checks)


if __name__ == "__main__":
    checked = verify(asyncio.run(run()))
    print(f"browser batch callbacks: {checked} assertions over blob, docs and sketch")
