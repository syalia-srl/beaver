"""Browser client tests for blob stores: one worker writes, another reopens."""

import asyncio
import os
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread

from playwright.async_api import async_playwright

ROOT = Path(__file__).resolve().parents[1]


async def run(page, phase):
    response = await asyncio.wait_for(
        page.evaluate(
            """phase => new Promise((resolve, reject) => {
                const w = new Worker('/tests/blob_worker.js', {type: 'module'});
                w.onmessage = e => { w.terminate(); resolve(e.data); };
                w.onerror = e => { w.terminate(); reject(Error(e.message)); };
                w.postMessage({phase});
            })""",
            phase,
        ),
        timeout=60,
    )
    if "error" in response:
        raise AssertionError(response["error"])
    return response["output"]


async def matrix():
    handler = partial(SimpleHTTPRequestHandler, directory=ROOT)
    server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
    Thread(target=server.serve_forever, daemon=True).start()
    try:
        async with async_playwright() as playwright:
            browser = await playwright.chromium.launch(
                executable_path=os.getenv("CHROMIUM")
            )
            try:
                page = await browser.new_page()
                await page.goto(f"http://127.0.0.1:{server.server_port}")

                written = await run(page, "write")
                keys = ["a", *[f"c{i}" for i in range(20)]]
                assert written["item"] == ["a", [0, 255, 1], {"kind": "raw", "n": 1}]
                assert written["keys"] == keys, written["keys"]
                assert written["items"] == 21
                assert written["count"] == 21
                assert written["contains"] == [True, False]
                assert written["missing"] == "DELETED"
                assert written["absent"] == "MISSING_KEY"
                assert written["dumped"] == [21, "AP8B"]
                assert written["copy"] == keys

                # A new worker opens the same OPFS file after the first was
                # terminated: the committed rows and their bytes survive.
                read = await run(page, "read")
                assert read == {"count": 21, "a": [0, 255, 1], "missing": "MISSING_KEY"}
                print("browser blob: write, terminate, reopen passed")
            finally:
                await browser.close()
    finally:
        server.shutdown()


if __name__ == "__main__":
    asyncio.run(matrix())
