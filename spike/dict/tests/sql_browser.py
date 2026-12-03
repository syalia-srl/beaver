"""Exercise local SQL through the browser's real OPFS worker."""

import asyncio
import os

from blob_browser import ROOT, SimpleHTTPRequestHandler, Thread, ThreadingHTTPServer
from functools import partial
from playwright.async_api import async_playwright


async def main():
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
                result = await asyncio.wait_for(
                    page.evaluate(
                        """() => new Promise((resolve, reject) => {
                        const worker = new Worker('/tests/sql_worker.js', {type: 'module'});
                        worker.onmessage = event => { worker.terminate(); resolve(event.data); };
                        worker.onerror = event => { worker.terminate(); reject(Error(event.message)); };
                        worker.postMessage(null);
                    })"""
                    ),
                    timeout=90,
                )
                if os.getenv("EXPECT_OLD_DRAIN_FAILURE"):
                    assert (
                        "terminal drain failure: expected INVALID_DATA"
                        in result.get("error", "")
                    ), (result)
                    print("Reviewed revision reproduced the terminal drain failure")
                else:
                    assert result == {"passed": True}, result
                    print("1 browser SQL worker contract passed")
            finally:
                await browser.close()
    finally:
        server.shutdown()


if __name__ == "__main__":
    asyncio.run(main())
