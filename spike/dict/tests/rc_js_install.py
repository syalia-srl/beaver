#!/usr/bin/env python3
"""Install a retained beaver-db tarball into a clean project and run it.

    python tests/rc_js_install.py --tarball dist/beaver-db-3.0.0-rc.1.tgz

The check never touches the source tree's ``web`` directory: it packs nothing,
installs the tarball with npm into a fresh directory, resolves the package
through its own exports, serves that directory and drives a dedicated module
worker in Chromium. Two workers prove that OPFS persisted the value.
"""

from __future__ import annotations

import argparse
import asyncio
import functools
import hashlib
import json
import os
import subprocess
import tempfile
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread

from playwright.async_api import async_playwright

WORKER = """
import { AsyncBeaverDB } from "ENTRY";

self.onmessage = async ({data: {phase}}) => {
    let db;
    try {
        db = await new AsyncBeaverDB("/rc-installed.db").connect();
        const settings = db.dict("settings");
        if (phase === "write") {
            await settings.set("theme", "dark");
            await settings.set("count", 3);
        } else {
            const theme = await settings.get("theme");
            const count = await settings.get("count");
            if (theme !== "dark" || count !== 3) {
                throw new Error(`reopen saw ${theme}/${count}`);
            }
        }
        const keys = [];
        for await (const key of settings.keys()) keys.push(key);
        self.postMessage({phase, keys: keys.sort()});
    } catch (error) {
        self.postMessage({phase, error: String(error)});
    } finally {
        if (db) await db.close();
    }
};
"""


def run(args, cwd):
    return subprocess.check_output(args, cwd=cwd, text=True)


class Quiet(SimpleHTTPRequestHandler):
    def log_message(self, format, *args):
        pass


async def exercise(project: Path, entry: str, chromium: str | None):
    worker_path = project / "rc_worker.js"
    worker_path.write_text(WORKER.replace("ENTRY", f"/{entry}"))
    (project / "index.html").write_text("<!doctype html><title>rc</title>")
    handler = functools.partial(Quiet, directory=project)
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            async with async_playwright() as playwright:
                browser = await playwright.chromium.launch(executable_path=chromium)
                try:
                    page = await browser.new_page()
                    await page.goto(f"http://127.0.0.1:{server.server_port}/index.html")
                    results = []
                    for phase in ("write", "reopen"):
                        result = await asyncio.wait_for(
                            page.evaluate(
                                """phase => new Promise((resolve, reject) => {
                                    const worker = new Worker('/rc_worker.js', {type: 'module'});
                                    worker.onmessage = ({data}) => { worker.terminate(); resolve(data); };
                                    worker.onerror = event => { worker.terminate(); reject(Error(event.message)); };
                                    worker.postMessage({phase});
                                })""",
                                phase,
                            ),
                            timeout=60,
                        )
                        assert "error" not in result, result
                        results.append(result)
                    return results, browser.version
                finally:
                    await browser.close()
        finally:
            server.shutdown()


async def main_async(args):
    tarball = args.tarball.resolve()
    digest = hashlib.sha256(tarball.read_bytes()).hexdigest()
    with tempfile.TemporaryDirectory(prefix="beaver-rc-npm-") as directory:
        project = Path(directory)
        (project / "package.json").write_text('{"private": true, "type": "module"}')
        run(
            [
                "npm",
                "install",
                "--ignore-scripts",
                "--offline",
                "--no-audit",
                "--no-fund",
                str(tarball),
            ],
            project,
        )
        entry_url = run(
            [
                "node",
                "--input-type=module",
                "-e",
                "import {fileURLToPath} from 'node:url'; "
                "console.log(fileURLToPath(import.meta.resolve('beaver-db')))",
            ],
            project,
        ).strip()
        entry = Path(entry_url).resolve()
        assert entry.is_file(), entry
        assert entry.is_relative_to(project / "node_modules"), entry
        relative = entry.relative_to(project).as_posix()
        results, version = await exercise(project, relative, args.chromium)
    print(
        json.dumps(
            {
                "tarball": tarball.name,
                "sha256": digest,
                "entry": relative,
                "chromium": version,
                "phases": results,
            },
            indent=2,
            sort_keys=True,
        )
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tarball", required=True, type=Path)
    parser.add_argument("--chromium", default=os.getenv("CHROMIUM"))
    args = parser.parse_args()
    asyncio.run(main_async(args))


if __name__ == "__main__":
    main()
