"""Browser client tests for documents: one worker writes, another reopens."""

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
                const w = new Worker('/tests/docs_worker.js', {type: 'module'});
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
                assert len(written["id"]) == 32
                assert written["fetched"] == {"title": "alpha beta", "meta": {"n": 1}}
                assert written["many"] == sorted(["b", written["id"]])
                assert written["count"] == 21, written["count"]
                expected = sorted([written["id"], *[f"c{i}" for i in range(20)]])
                assert written["hits"] == expected, written["hits"]
                assert written["fuzzy"] == expected, written["fuzzy"]
                assert written["scores"] is True
                assert written["filtered"] == ["c19", "c18"], written["filtered"]
                assert written["pages"] == [
                    ["c19", "c18"],
                    ["c18"],
                    ["c19", "c18"],
                    ["c19"],
                    [],
                    [],
                    ["c19"],
                ], written["pages"]
                assert written["boundaryPages"] == [
                    ["c19", "c18"],
                    ["c19", "c18"],
                    [],
                ], written["boundaryPages"]
                assert written["rejectedPages"] == 16, written["rejectedPages"]
                assert written["reusedPage"] == ["c18"], written["reusedPage"]
                assert written["missing"] == "DROPPED"
                assert written["envelope"] == {
                    "type": "Documents",
                    "name": "notes",
                    "count": 21,
                }
                assert written["copy"] == 21
                assert written["copyHit"] == 21

                # A new worker opens the same OPFS file after the first was
                # terminated: documents and both indexes survive.
                read = await run(page, "read")
                assert read == {
                    "count": 21,
                    "hits": 21,
                    "missing": "MISSING_KEY",
                    "ids": 21,
                }, read
                print(
                    "browser docs: 3 endpoint queries, 16 invalid inputs, and reuse passed"
                )
                print("browser docs: write, terminate, reopen passed")
            finally:
                await browser.close()
    finally:
        server.shutdown()


if __name__ == "__main__":
    asyncio.run(matrix())
