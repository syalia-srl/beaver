from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import os
from threading import Thread
from playwright.sync_api import sync_playwright

root = Path(__file__).resolve().parents[1]
server = ThreadingHTTPServer(
    ("127.0.0.1", 0), partial(SimpleHTTPRequestHandler, directory=root)
)
Thread(target=server.serve_forever, daemon=True).start()
try:
    with sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=os.getenv("CHROMIUM"))
        page = browser.new_page()
        page.goto(f"http://127.0.0.1:{server.server_port}")
        counts = {}
        for phase in ("write", "interrupt", "reopen"):
            page.reload()
            result = page.evaluate(
                """phase => new Promise((resolve,reject) => {
                const worker = new Worker('/tests/worker.js', {type:'module'});
                const timeout = setTimeout(()=>reject(Error('worker timed out')),60000);
                worker.onerror = e=>reject(Error(e.message));
                worker.onmessage = e=>{
                    clearTimeout(timeout);
                    worker.terminate();
                    resolve(e.data);
                };
                worker.postMessage(phase);
            })""",
                phase,
            )
            assert result["ok"], (phase, result)
            counts[phase] = result["checks"]
        print(
            f"Chromium {browser.version}: {sum(counts.values())} assertions across {len(counts)} worker phases {counts}"
        )
finally:
    server.shutdown()
