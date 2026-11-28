"""Verify Python → Chromium → Python interchange with real installed clients."""

import asyncio
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from io import StringIO
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Thread

from playwright.async_api import async_playwright

if os.environ.get("BEAVER_REFERENCE"):
    from beaver import AsyncBeaverDB
else:
    from beaver_spike import AsyncBeaverDB


async def run(directory):
    root = Path(__file__).resolve().parents[1]
    handler = partial(SimpleHTTPRequestHandler, directory=root)
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            db = AsyncBeaverDB(str(Path(directory) / "interop.db"))
            await db.connect()
            try:
                source = db.dict("interop")
                record = {
                    "$serde_json::private::Number": "42",
                    "text": "café",
                    "n": 2**53 - 1,
                }
                await source.set("from-python", record)
                async with async_playwright() as pw:
                    browser = await pw.chromium.launch(
                        executable_path=os.getenv("CHROMIUM")
                    )
                    page = await browser.new_page()
                    await page.goto(f"http://127.0.0.1:{server.server_port}")
                    for fmt in ("json", "jsonl"):
                        buf = StringIO()
                        await source.dump(buf, format=fmt)
                        response = await asyncio.wait_for(
                            page.evaluate(
                                """data => new Promise((resolve, reject) => {
                            const worker = new Worker('/tests/browser_exchange.js', {type: 'module'});
                            worker.onerror = event => {worker.terminate(); reject(Error(event.message));};
                            worker.onmessage = event => {worker.terminate(); resolve(event.data);};
                            worker.postMessage(data);
                        })""",
                                {"format": fmt, "dump": buf.getvalue()},
                            ),
                            timeout=30,
                        )
                        assert "error" not in response, response
                        dest = db.dict("return-" + fmt)
                        await dest.load(StringIO(response["dump"]), format=fmt)
                        assert await dest.get("from-python") == record
                        assert await dest.get("from-browser") == [record, None, False]
                    await browser.close()
            finally:
                await db.close()
        finally:
            server.shutdown()


if __name__ == "__main__":
    with TemporaryDirectory() as directory:
        asyncio.run(run(directory))
    print("Python and Chromium exchanged both JSON and JSONL dictionaries")
