"""Exercise the browser sketch client in Chromium.

The shared core and the Python binding have their own suites; this checks the
surface the JavaScript wrapper adds: byte and canonical-JSON items, the two
dials, merge, clear and the transaction scope.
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
                    const w = new Worker('/tests/sketch_worker.js', {type: 'module'});
                    w.onmessage = e => {w.terminate(); resolve(e.data);};
                    w.onerror = e => {w.terminate(); reject(Error(e.message));};
                    w.postMessage({path});
                })""",
                        "/sketch-ops.db",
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
    assert result["contains"] == [True, False], result
    assert result["many"] == [True, True, False], result
    assert result["pending"] == {"pending": 3, "exists": False}, result["pending"]
    after = result["after"]
    assert after["pending"] == 0 and after["exists"] is True, after
    assert after["revision"] >= 1, after
    assert after["bytes"] > 64, after
    assert 2 <= after["estimate"] <= 6, after
    assert 2 <= result["count"] <= 6, result["count"]
    assert result["merged"] == [True, True], result["merged"]
    assert result["canonical"] is True, result
    assert result["modelsEncoding"] == "json", result
    assert result["senders"]["bits"] == 0, result["senders"]
    assert result["senders"]["p"] >= 4, result["senders"]
    assert result["noFilter"] == "INVALID_DATA", result
    assert result["rawObject"] == "INVALID_DATA", result
    assert result["cleared"] == [False, 0], result["cleared"]
    assert result["mismatch"] == "INVALID_DATA", result
    assert result["committed"] is True, result
    assert result["insideTransaction"] is True, result
    assert result["rolledBack"] is False, result
    assert abs(result["legacy"]["membership"] - 0.02) < 1e-6, result["legacy"]
    assert abs(result["legacy"]["count"] - 0.02) < 1e-6, result["legacy"]
    assert result["bothDials"] == "INVALID_DATA", result
    assert result["blankName"] == "INVALID_DATA", result
    assert result["badEncoding"] == "INVALID_DATA", result
    assert result["cancelled"] == "CANCELLED", result
    assert result["scopeUsed"] is True, result
    assert result["bytes"] > 64, result["bytes"]
    assert result["persisted"] is True, result
    return 29


if __name__ == "__main__":
    checked = verify(asyncio.run(run()))
    print(
        f"browser sketch client: {checked} assertions over items, merge, clear and reopen"
    )
