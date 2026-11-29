"""Exercise the Rust-only coverage probe in Chromium with real OPFS."""

import asyncio
import json
import os
import sys
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread

from playwright.async_api import async_playwright


async def check(url, directory):
    async with async_playwright() as playwright:
        browser = await playwright.chromium.launch(
            executable_path=os.getenv("CHROMIUM_PATH"),
            args=["--no-sandbox"],
        )
        page = await browser.new_page()
        await page.goto(url)
        result = await asyncio.wait_for(
            page.evaluate(
                """async () => {
            const layout = await (await fetch("/layout.json")).json();
            const source = `
                import init, { exercise_queue, install_opfs } from "${location.href}probe.mjs";
                onmessage = async ({data: {mode, layout}}) => {
                    try {
                        const {memory} = await init();
                        function report(phase) {
                            const view = new DataView(memory.buffer);
                            const counters = layout.map(([, , address, length]) =>
                                Array.from({length}, (_, index) =>
                                    view.getBigUint64(address + index * 8, true).toString()));
                            postMessage({phase, counters});
                        }
                        if (mode) {
                            await install_opfs();
                            if (mode === "hold") {
                                const timer = setInterval(() => {
                                    if (self.queueWriteHeld) {
                                        clearInterval(timer);
                                        report("held");
                                    }
                                }, 5);
                            }
                        }
                        await exercise_queue(mode ? "/queue-probe.db" : undefined, mode);
                        report("complete");
                    } catch (error) {
                        postMessage({error: String(error), stack: error.stack});
                    }
                };`;
            const script = URL.createObjectURL(new Blob([source], {type: "text/javascript"}));
            async function run(mode, expected) {
                const worker = new Worker(script, {type: "module"});
                const result = await new Promise((resolve, reject) => {
                    worker.onmessage = ({data}) => resolve(data);
                    worker.onerror = ({message}) => reject(Error(message));
                    worker.postMessage({mode, layout});
                });
                worker.terminate();
                if (result.phase !== expected) throw Error(JSON.stringify(result));
                return result;
            }
            return [await run(undefined, "complete"), await run("hold", "held"),
                    await run("recover", "complete")];
        }"""
            ),
            timeout=30,
        )
        assert [entry["phase"] for entry in result] == ["complete", "held", "complete"]
        (directory / "chromium-counters.json").write_text(
            json.dumps([entry["counters"] for entry in result])
        )
        await browser.close()
        print(f"{len(result)} Chromium worker phases passed")


if __name__ == "__main__":
    directory = Path(sys.argv[1]).resolve()
    handler = partial(SimpleHTTPRequestHandler, directory=directory)
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            asyncio.run(check(f"http://127.0.0.1:{server.server_port}/", directory))
        finally:
            server.shutdown()
            thread.join()
