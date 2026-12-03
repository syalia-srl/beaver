"""Compare a clean npm install in Chromium with the installed Python and Rust APIs."""

import asyncio
import hashlib
import json
import math
import os
import shutil
import subprocess
import tempfile
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread

from playwright.async_api import async_playwright

TESTS = Path(__file__).resolve().parent
ROOT = TESTS.parent
PACKAGE = "@beaver-internal/browser-candidate"


def run(args, cwd):
    return subprocess.check_output(args, cwd=cwd, text=True)


def install(web, scratch):
    entries = json.loads(
        run(["npm", "pack", "--ignore-scripts", "--json", str(web)], scratch)
    )
    tarball = scratch / entries[0]["filename"]
    assert {item["path"] for item in entries[0]["files"]} == {
        "package.json",
        "beaver.js",
        "pkg/beaver_dict.js",
        "pkg/beaver_dict_bg.wasm",
    }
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
        scratch,
    )
    entry_url = run(
        [
            "node",
            "--input-type=module",
            "-e",
            f"import {{fileURLToPath}} from 'node:url'; console.log(fileURLToPath(import.meta.resolve('{PACKAGE}')))",
        ],
        scratch,
    ).strip()
    entry = Path(entry_url)
    assert entry.is_file() and entry.is_relative_to(scratch / "node_modules")
    print(f"npm candidate SHA-256 {hashlib.sha256(tarball.read_bytes()).hexdigest()}")
    return "/" + entry.relative_to(scratch).as_posix()


class QuietHandler(SimpleHTTPRequestHandler):
    def log_message(self, format, *args):
        pass


async def browser_results(scratch, entry):
    handler = partial(QuietHandler, directory=scratch)
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            async with async_playwright() as playwright:
                browser = await playwright.chromium.launch(
                    executable_path=os.getenv("CHROMIUM")
                )
                try:
                    page = await browser.new_page()
                    await page.goto(f"http://127.0.0.1:{server.server_port}/index.html")
                    outputs = []
                    for phase in ("write", "reopen"):
                        result = await asyncio.wait_for(
                            page.evaluate(
                                """data => new Promise((resolve, reject) => {
                                    const worker = new Worker('/document_queries_worker.js', {type: 'module'});
                                    let frames = 0;
                                    worker.onmessage = ({data}) => {
                                        if (data.waiting) {
                                            requestAnimationFrame(() => { frames++; worker.postMessage("abort query"); });
                                            return;
                                        }
                                        worker.terminate();
                                        resolve({...data, frames});
                                    };
                                    worker.onerror = event => { worker.terminate(); reject(Error(event.message)); };
                                    worker.postMessage(data);
                                })""",
                                {"entry": entry, "phase": phase},
                            ),
                            timeout=60,
                        )
                        assert "error" not in result, result
                        if phase == "write":
                            assert result["frames"] > 0, result
                        outputs.append(result["output"])
                    print(
                        f"Chromium {browser.version}: abort, animation frame and new-worker reopen passed"
                    )
                    return outputs
                finally:
                    await browser.close()
        finally:
            server.shutdown()


def compare(fixture, lanes):
    errors = {
        "Chromium": {"fts": "INVALID_DATA", "sqlite": "STORAGE_ERROR"},
        "reopen": {"fts": "INVALID_DATA", "sqlite": "STORAGE_ERROR"},
        "Rust": {"fts": "fts", "sqlite": "sqlite"},
        "Python 3.0": {"fts": "ValueError", "sqlite": "RuntimeError"},
        "Python 2.5": {"fts": "OperationalError", "sqlite": "OperationalError"},
    }
    for name, spec in fixture["queries"].items():
        reference = lanes["Python 2.5"][name]
        for lane, results in lanes.items():
            assert results.keys() == fixture["queries"].keys(), lane
            rows = results[name]
            if spec.get("error"):
                assert rows == {"error": errors[lane][spec["error"]]}, (
                    lane,
                    name,
                    rows,
                )
                continue
            ids = [row["document"]["id"] for row in rows]
            if spec.get("ties"):
                assert sorted(ids) == sorted(spec["ids"]), (lane, name, ids)
                scores = [row["score"] for row in rows]
                assert scores == sorted(scores, reverse=True), (lane, name, scores)
            else:
                assert ids == spec["ids"], (lane, name, ids)
            expected = {row["document"]["id"]: row for row in reference}
            for row in rows:
                key = row["document"]["id"]
                assert row["document"] == {"id": key, "body": fixture["rows"][key]}, (
                    lane,
                    name,
                    row,
                )
                score, ref_score = row["score"], expected[key]["score"]
                if spec.get("fts"):
                    assert score < 0 and math.isclose(score, ref_score, rel_tol=1e-9), (
                        lane,
                        name,
                        score,
                        ref_score,
                    )
                elif spec.get("fuzzy"):
                    assert score > 0 and score == ref_score, (
                        lane,
                        name,
                        score,
                        ref_score,
                    )
                else:
                    assert score is None and ref_score is None, (
                        lane,
                        name,
                        score,
                        ref_score,
                    )
    print(
        f"{len(fixture['queries'])} query cases agree across {len(lanes)} lanes, with runtime-specific exceptions"
    )


async def main():
    with tempfile.TemporaryDirectory(prefix="beaver-document-queries-") as temp:
        scratch = Path(temp)
        (scratch / "index.html").write_text(
            "<!doctype html><title>Document query test</title>"
        )
        for filename in (
            "document_queries_worker.js",
            "document_queries.json",
            "document_queries_python.py",
        ):
            shutil.copyfile(TESTS / filename, scratch / filename)
        entry = install(ROOT / "web", scratch)
        fixture = json.loads((scratch / "document_queries.json").read_text())
        chromium, reopened = await browser_results(scratch, entry)
        lanes = {"Chromium": chromium, "reopen": reopened}
        for version in ("25", "30"):
            python = str(Path(os.environ[f"PY{version}"]).absolute())
            lanes[f"Python {version[0]}.{version[1]}"] = json.loads(
                run(
                    [
                        python,
                        "-I",
                        "document_queries_python.py",
                        version,
                        "document_queries.json",
                    ],
                    scratch,
                )
            )
        lanes["Rust"] = json.loads(
            run(
                [
                    "cargo",
                    "run",
                    "--quiet",
                    "--release",
                    "--locked",
                    "--example",
                    "document_queries",
                    "--",
                    str(scratch / "rust.db"),
                ],
                ROOT,
            )
        )
        compare(fixture, lanes)


if __name__ == "__main__":
    asyncio.run(main())
