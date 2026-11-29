"""Run browser client tests with the installed 2.5.0 client and Chromium."""

import asyncio
import copy
import json
import os
import random
import sqlite3
from contextlib import closing
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from importlib.metadata import version
from io import StringIO
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Thread

from beaver import AsyncBeaverDB
from playwright.async_api import async_playwright
from opfs_fixture import transfer_sqlite

ROOT = Path(__file__).resolve().parents[1]
COUNTERS = []
COUNTER_SPANS = None
if layout := os.getenv("LIST_WASM_LAYOUT"):
    COUNTER_SPANS = [entry[2:] for entry in json.loads(Path(layout).read_text())]
RECORDS = [None, False, {"n": 2**53 - 1, "text": "café"}, [7, None], {"id": 4}]


class BrowserCoverage:
    """Collect window coverage and attach to worker targets before their modules execute."""

    def __init__(self, cdp):
        self.cdp = cdp
        self.calls = {}
        self.sequence = 0
        self.ready = asyncio.Queue()
        self.results = []
        cdp.on("Target.attachedToTarget", self.attach)
        cdp.on("Target.receivedMessageFromTarget", self.receive)

    async def attach(self, event):
        if event["targetInfo"]["type"] == "worker":
            session = event["sessionId"]
            await self.send(session, "Profiler.enable")
            await self.send(
                session,
                "Profiler.startPreciseCoverage",
                {
                    "callCount": True,
                    "detailed": True,
                },
            )
            await self.send(session, "Runtime.runIfWaitingForDebugger")
            self.ready.put_nowait(session)

    async def send(self, session, method, params=None):
        self.sequence += 1
        identifier = self.sequence
        future = asyncio.get_running_loop().create_future()
        self.calls[identifier] = future
        await self.cdp.send(
            "Target.sendMessageToTarget",
            {
                "sessionId": session,
                "message": json.dumps(
                    {"id": identifier, "method": method, "params": params or {}}
                ),
            },
        )
        return await asyncio.wait_for(future, 10)

    def receive(self, event):
        message = json.loads(event["message"])
        if "id" in message:
            future = self.calls.pop(message["id"])
            if "error" in message:
                future.set_exception(RuntimeError(message["error"]))
            else:
                future.set_result(message["result"])

    async def collect(self, *, window=False):
        async def command(method, params=None):
            if window:
                return await self.cdp.send(method, params)
            return await self.send(session, method, params)

        session = None if window else await asyncio.wait_for(self.ready.get(), 10)
        profile = await command("Profiler.takePreciseCoverage")
        scripts = [
            record
            for record in profile["result"]
            if record["url"].endswith("/web/beaver.js")
        ]
        assert len(scripts) == 1, [record["url"] for record in profile["result"]]
        scripts[0]["context"] = "window" if window else "worker"
        self.results.extend(scripts)
        if COUNTER_SPANS is not None:
            sample = await command(
                "Runtime.evaluate",
                {
                    "expression": f"""(async () => {{
                    const module = await import(new URL("/web/pkg/beaver_dict.js", location.href));
                    const {{memory}} = await module.default();
                    return {json.dumps(COUNTER_SPANS)}.map(([address, count]) =>
                        Array.from(new BigUint64Array(memory.buffer, address, count), String));
                }})()""",
                    "awaitPromise": True,
                    "returnByValue": True,
                },
            )
            assert "exceptionDetails" not in sample, sample
            COUNTERS.append(
                {
                    "context": scripts[0]["context"],
                    "counters": sample["result"]["value"],
                }
            )


async def run_worker(
    page, coverage, worker="list_worker.js", message=None, while_open=None, **args
):
    try:
        result = await asyncio.wait_for(
            page.evaluate(
                """({script, args}) => new Promise((resolve, reject) => {
                const worker = new Worker('/tests/' + script, {type: 'module'});
                self.listWorker = worker;
                worker.onmessage = ({data}) => resolve(data);
                worker.onerror = event => reject(Error(event.message));
                worker.postMessage(args);
            })""",
                {"script": worker, "args": args if message is None else message},
            ),
            120,
        )
        await coverage.collect()
        assert "error" not in result, result
        if while_open is not None:
            await while_open()
        return result
    finally:
        await page.evaluate(
            "self.listWorker?.terminate(); self.listWorker = undefined;"
        )


async def values(list_):
    return [value async for value in list_]


async def exchange(page, coverage, directory):
    db = AsyncBeaverDB(str(Path(directory) / "reference.db"))
    await db.connect()
    counts = {}
    try:
        source = db.list("exchange")
        for record in RECORDS:
            await source.push(record)
        for fmt in ("json", "jsonl"):
            output = StringIO()
            await source.dump(output, format=fmt)
            result = await run_worker(
                page,
                coverage,
                phase="exchange",
                format=fmt,
                dump=output.getvalue(),
                expected=RECORDS,
            )
            destination = db.list(f"browser-{fmt}")
            await destination.load(StringIO(result["dump"]), format=fmt)
            assert await values(destination) == [*RECORDS, ["from-browser", None]]
            counts[fmt] = result["checks"] + 1
    finally:
        await db.close()
    return counts


def oracle_sequences():
    result = []
    for seed in (17, 71, 2026):
        rng = random.Random(seed)
        state = []
        cases = []
        for turn in range(256):
            op = rng.choice(
                (
                    "push",
                    "prepend",
                    "insert",
                    "get",
                    "set",
                    "delete",
                    "pop",
                    "deque",
                    "getSlice",
                    "contains",
                )
            )
            value = rng.choice((None, False, "café", {"record": [turn, None]}, 7))
            index = rng.randrange(-len(state) - 2, len(state) + 3)
            args = []
            expected = None
            index_error = False
            if op == "push":
                args = [value]
                state.append(value)
            elif op == "prepend":
                args = [value]
                state.insert(0, value)
            elif op == "insert":
                args = [index, value]
                state.insert(max(0, index), value)
            elif op in ("get", "set", "delete"):
                args = [index, value] if op == "set" else [index]
                if not -len(state) <= index < len(state):
                    index_error = True
                elif op == "get":
                    expected = {"value": state[index]}
                elif op == "set":
                    state[index] = value
                else:
                    del state[index]
            elif op in ("pop", "deque"):
                if state:
                    expected = {"value": state.pop(-1 if op == "pop" else 0)}
            elif op == "getSlice":
                stop = rng.randrange(-len(state) - 2, len(state) + 3)
                args = [{"start": index, "stop": stop}]
                expected = {"value": state[index:stop]}
            else:
                args = [value]
                expected = {"value": value in state}
            cases.append(
                dict(
                    op=op,
                    args=args,
                    expected=expected,
                    indexError=index_error,
                    state=copy.deepcopy(state),
                )
            )
        result.append(dict(seed=seed, cases=cases, state=state))
    return result


async def sqlite_exchange(page, coverage, directory):
    path = Path(directory) / "files.db"
    db = await AsyncBeaverDB(str(path)).connect()
    try:
        for value in RECORDS:
            await db.list("exchange").push(value)
        await db.list("unsafe").push(2**53 + 1)
        await db.list("constraint-sentinel").push(999)
        encrypted = db.dict("bad-ciphertext", secret="fixture")
        await encrypted.set("bad", 1)
    finally:
        await db.close()
    with closing(sqlite3.connect(path)) as sql:
        assert sql.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        assert sql.execute("PRAGMA journal_mode=DELETE").fetchone() == ("delete",)
        sql.executescript(
            """
            CREATE UNIQUE INDEX list_import_failure ON __beaver_lists__(item_value)
            WHERE item_value = '999';
            INSERT INTO __beaver_dicts__ (dict_name, key, value)
                VALUES ('__security__', 'bad-metadata', 'null');
            UPDATE __beaver_dicts__ SET value='invalid token'
                WHERE dict_name='bad-ciphertext' AND key='bad';
            INSERT INTO __beaver_dicts__ (dict_name, key, value) VALUES
                ('pop-failure', 'unsafe', '9007199254740992'),
                ('pop-failure', 'protected', '1');
        """
        )
    await run_worker(page, coverage, phase="file-stub")
    await transfer_sqlite(page, list(path.read_bytes()))
    result = await run_worker(page, coverage, phase="file-roundtrip", expected=RECORDS)
    browser_file = Path(directory) / "browser.db"
    browser_file.write_bytes(bytes(await transfer_sqlite(page)))
    with closing(sqlite3.connect(browser_file)) as sql:
        assert sql.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        assert sql.execute("PRAGMA user_version").fetchone() == (1,)
    db = await AsyncBeaverDB(str(browser_file)).connect()
    try:
        assert await values(db.list("exchange")) == [*RECORDS, "sqlite-from-browser"]
        assert await db.list("unsafe").get(0) == 2**53 + 1
    finally:
        await db.close()
    with closing(sqlite3.connect(path)) as sql:
        sql.execute("PRAGMA user_version=999")
    await transfer_sqlite(page, list(path.read_bytes()))
    unsupported = await run_worker(
        page, coverage, worker="coverage_worker.js", phase="unsupported-schema"
    )
    return result["checks"] + 6, unsupported["checks"]


async def check_window(page, coverage):
    await coverage.cdp.send("Profiler.enable")
    await coverage.cdp.send(
        "Profiler.startPreciseCoverage", {"callCount": True, "detailed": True}
    )
    checks = await page.evaluate(
        """async () => {
        const {AsyncBeaverDB} = await import('/web/beaver.js');
        const wasm = await import('/web/pkg/beaver_dict.js');
        let checks = 0;
        async function rejects(operation, message) {
            try { await operation(); }
            catch (error) {
                if (error.code !== 'STORAGE_ERROR' || !message.test(error.message)) throw error;
                checks++;
                return;
            }
            throw Error('expected window storage rejection');
        }
        await rejects(() => new AsyncBeaverDB(':memory:').connect(), /requires a dedicated module worker/);
        await wasm.default();
        await rejects(() => wasm.install_opfs(), /support/i);
        return checks;
    }"""
    )
    await coverage.collect(window=True)
    return checks


async def main(url, directory):
    async with async_playwright() as pw:
        browser = await pw.chromium.launch(executable_path=os.getenv("CHROMIUM"))
        context = await browser.new_context()
        page = await context.new_page()
        await page.goto(url)
        contender = await context.new_page()
        await contender.goto(url)
        cdp = await page.context.new_cdp_session(page)
        coverage = BrowserCoverage(cdp)
        await cdp.send(
            "Target.setAutoAttach",
            {
                "autoAttach": True,
                "waitForDebuggerOnStart": True,
                "flatten": False,
            },
        )
        counts = {}
        oracle = oracle_sequences()

        async def check_contender():
            other_cdp = await contender.context.new_cdp_session(contender)
            other = BrowserCoverage(other_cdp)
            await other_cdp.send(
                "Target.setAutoAttach",
                {
                    "autoAttach": True,
                    "waitForDebuggerOnStart": True,
                    "flatten": False,
                },
            )
            result = await run_worker(contender, other, phase="pool-blocked")
            counts["pool_blocked"] = result["checks"]
            coverage.results.extend(other.results)

        for phase in ("contract", "interrupt", "reopen"):
            result = await run_worker(
                page,
                coverage,
                phase=phase,
                oracle=oracle,
                while_open=check_contender if phase == "interrupt" else None,
            )
            counts[phase] = result["checks"]
        counts.update(await exchange(page, coverage, directory))
        counts["sqlite"], unsupported = await sqlite_exchange(page, coverage, directory)
        print(
            f"Chromium {browser.version}, installed beaver-db {version('beaver-db')}: "
            f"{sum(counts.values())} assertions {counts}"
        )
        dictionary = {}
        for phase in ("write", "interrupt", "reopen"):
            result = await run_worker(page, coverage, worker="worker.js", message=phase)
            assert result["ok"], result
            dictionary[phase] = result["checks"]
        print(
            f"Dictionary regression: {sum(dictionary.values())} assertions {dictionary}"
        )
        focused = await run_worker(page, coverage, worker="coverage_worker.js")
        window = await check_window(page, coverage)
        print(
            f"Focused browser errors: {focused['checks'] + window + unsupported} assertions "
            f"(worker {focused['checks']}, OPFS schema {unsupported}, window {window})"
        )
        assert len(coverage.results) == 14, len(coverage.results)
        if profile := os.getenv("LIST_V8_PROFILE"):
            Path(profile).write_text(json.dumps(coverage.results))
        if COUNTER_SPANS is not None:
            Path(os.environ["LIST_WASM_COUNTERS"]).write_text(json.dumps(COUNTERS))
        await browser.close()


if __name__ == "__main__":
    handler = partial(SimpleHTTPRequestHandler, directory=ROOT)
    with (
        TemporaryDirectory() as directory,
        ThreadingHTTPServer(("127.0.0.1", 0), handler) as server,
    ):
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            asyncio.run(main(f"http://127.0.0.1:{server.server_port}", directory))
        finally:
            server.shutdown()
