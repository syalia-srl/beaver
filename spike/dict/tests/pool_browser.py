"""Exercise worker-local SAH pool growth with Chromium and real OPFS quotas."""

import asyncio
import json
import os
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread

from playwright.async_api import async_playwright

from list_browser import COUNTERS, COUNTER_SPANS, ROOT, BrowserCoverage, run_worker


async def main(url):
    async with async_playwright() as pw:
        browser = await pw.chromium.launch(executable_path=os.getenv("CHROMIUM"))
        page = await browser.new_page()
        await page.goto(url)
        cdp = await page.context.new_cdp_session(page)
        coverage = BrowserCoverage(cdp)
        await cdp.send(
            "Target.setAutoAttach",
            {"autoAttach": True, "waitForDebuggerOnStart": True, "flatten": False},
        )

        async def run(phase):
            result = await run_worker(page, coverage, "pool_worker.js", message=phase)
            checks = result["checks"]
            print(f"{phase}: {checks} assertions", flush=True)
            return checks

        checks = sum([await run(phase) for phase in ("install", "create", "reopen")])
        # Opening the next distinct database needs another slot. Restrict the
        # actual Chromium quota for this origin, then lift it and try again.
        await cdp.send(
            "Storage.overrideQuotaForOrigin", {"origin": url, "quotaSize": 1}
        )
        try:
            checks += await run("quota")
        finally:
            await cdp.send("Storage.overrideQuotaForOrigin", {"origin": url})
        checks += await run("retry")
        checks += await run("metadata-failure")
        checks += await run("recovery")
        if profile := os.getenv("LIST_V8_PROFILE"):
            Path(profile).write_text(json.dumps(coverage.results))
        if COUNTER_SPANS is not None:
            Path(os.environ["LIST_WASM_COUNTERS"]).write_text(json.dumps(COUNTERS))
        print(f"Chromium {browser.version}: {checks} pool assertions")
        await browser.close()


if __name__ == "__main__":
    handler = partial(SimpleHTTPRequestHandler, directory=ROOT)
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            asyncio.run(main(f"http://127.0.0.1:{server.server_port}"))
        finally:
            server.shutdown()
