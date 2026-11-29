"""Exercise the browser queue client in Chromium against a 2.5.0 witness."""

import asyncio
import json
import math
import os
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

from list_browser import COUNTERS, COUNTER_SPANS, ROOT, BrowserCoverage, run_worker
from opfs_fixture import transfer_sqlite

RECORDS = [
    (None, 1.5),
    (False, -2.25),
    ({"n": 2**53 - 1, "text": "café"}, 0.0),
    ([7, None], 1.5),
    ("", -2.25),
]
EXPECTED = [value for value, priority in sorted(RECORDS, key=lambda row: row[1])]
RECEIVED = [*EXPECTED[:3], {"from": "browser"}, *EXPECTED[3:]]


async def rows(queue):
    return [item async for item in queue]


async def exchange(page, coverage, directory):
    db = AsyncBeaverDB(str(Path(directory) / "reference.db"))
    await db.connect()
    counts = {}
    try:
        source = db.queue("exchange")
        for value, priority in RECORDS:
            await source.put(value, priority=priority)
        for fmt in ("json", "jsonl"):
            output = StringIO()
            await source.dump(output, format=fmt)
            result = await run_worker(
                page,
                coverage,
                worker="queue_worker.js",
                phase="exchange",
                format=fmt,
                dump=output.getvalue(),
                expected=EXPECTED,
            )
            destination = db.queue(f"browser-{fmt}")
            await destination.load(StringIO(result["dump"]), format=fmt)
            assert [item.data for item in await rows(destination)] == RECEIVED
            counts[fmt] = result["checks"] + 1
    finally:
        await db.close()
    return counts


async def sqlite_exchange(page, coverage, directory):
    path = Path(directory) / "files.db"
    db = await AsyncBeaverDB(str(path)).connect()
    try:
        source = db.queue("exchange")
        for value, priority in RECORDS:
            await source.put(value, priority=priority)
        await db.queue("unsafe").put(2**53, 0)
    finally:
        await db.close()
    with closing(sqlite3.connect(path)) as sql:
        assert sql.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        assert sql.execute("PRAGMA journal_mode=DELETE").fetchone() == ("delete",)
        insert = (
            "INSERT INTO __beaver_priority_queues__"
            " (queue_name, priority, timestamp, data) VALUES (?, ?, ?, ?)"
        )
        fields = [
            ("fields", -math.inf, 1.0, '"priority-negative"'),
            ("fields", 3.0, -math.inf, '"timestamp-negative"'),
            ("fields", 4.0, math.inf, '"timestamp-positive"'),
            ("fields", math.inf, 2.0, '"priority-positive"'),
        ]
        # A separate queue makes the timestamp operand the head of the select.
        stamps = [
            ("stamps", 1.0, -math.inf, '"stamp-negative"'),
            ("stamps", 2.0, math.inf, '"stamp-positive"'),
        ]
        for row in [*fields, *stamps]:
            sql.execute(insert, row)
        sql.execute(insert, ("notjson", 0.0, 1.0, "not json"))
        sql.execute(insert, ("nan-data", 0.0, 1.0, "NaN"))
        sql.commit()

        def field_rows(name):
            return sql.execute(
                "SELECT rowid, priority, timestamp, typeof(priority), typeof(timestamp),"
                " hex(data) FROM __beaver_priority_queues__ WHERE queue_name=?"
                " ORDER BY priority, timestamp, rowid",
                (name,),
            ).fetchall()

        fields_before = field_rows("fields")
        stamps_before = field_rows("stamps")
        assert [(row[1], row[2]) for row in fields_before] == [
            (-math.inf, 1.0),
            (3.0, -math.inf),
            (4.0, math.inf),
            (math.inf, 2.0),
        ]
        assert [(row[1], row[2]) for row in stamps_before] == [
            (1.0, -math.inf),
            (2.0, math.inf),
        ]
        assert [bytes.fromhex(row[5]).decode() for row in fields_before] == [
            row[3] for row in fields
        ]
        assert [bytes.fromhex(row[5]).decode() for row in stamps_before] == [
            row[3] for row in stamps
        ]
        sql.execute(
            "CREATE UNIQUE INDEX queue_import_failure"
            " ON __beaver_priority_queues__(data)"
        )
    await run_worker(page, coverage, worker="queue_worker.js", phase="file-stub")
    await transfer_sqlite(page, list(path.read_bytes()))
    result = await run_worker(
        page,
        coverage,
        worker="queue_worker.js",
        phase="file-roundtrip",
        expected=EXPECTED,
    )
    browser_file = Path(directory) / "browser.db"
    browser_file.write_bytes(bytes(await transfer_sqlite(page)))
    with closing(sqlite3.connect(browser_file)) as sql:
        assert sql.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        assert sql.execute("PRAGMA user_version").fetchone() == (1,)
        # Nonportable rows survive every rejected decode.
        assert sql.execute(
            "SELECT count(*) FROM __beaver_priority_queues__"
            " WHERE queue_name='unsafe'"
        ).fetchone() == (1,)
        # Rejected nonfinite fields keep every row, byte for byte, through the
        # root, scoped and reopened gets exercised by the worker.
        assert (
            sql.execute(
                "SELECT rowid, priority, timestamp, typeof(priority), typeof(timestamp),"
                " hex(data) FROM __beaver_priority_queues__ WHERE queue_name='fields'"
                " ORDER BY priority, timestamp, rowid"
            ).fetchall()
            == fields_before
        )
        assert (
            sql.execute(
                "SELECT rowid, priority, timestamp, typeof(priority), typeof(timestamp),"
                " hex(data) FROM __beaver_priority_queues__ WHERE queue_name='stamps'"
                " ORDER BY priority, timestamp, rowid"
            ).fetchall()
            == stamps_before
        )
    db = await AsyncBeaverDB(str(browser_file)).connect()
    try:
        assert [item.data for item in await rows(db.queue("exchange"))] == RECEIVED
    finally:
        await db.close()
    return result["checks"] + 10


async def check_window(page, coverage):
    await coverage.cdp.send("Profiler.enable")
    await coverage.cdp.send(
        "Profiler.startPreciseCoverage", {"callCount": True, "detailed": True}
    )
    checks = await page.evaluate(
        """async () => {
        const {AsyncBeaverDB} = await import('/web/beaver.js');
        let checks = 0;
        try { await new AsyncBeaverDB(':memory:').connect(); }
        catch (error) {
            if (error.code !== 'STORAGE_ERROR') throw error;
            checks++;
        }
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
            result = await run_worker(
                contender, other, worker="queue_worker.js", phase="pool-blocked"
            )
            counts["pool_blocked"] = result["checks"]
            coverage.results.extend(other.results)

        for phase in ("contract", "interrupt", "reopen"):
            result = await run_worker(
                page,
                coverage,
                worker="queue_worker.js",
                phase=phase,
                while_open=check_contender if phase == "interrupt" else None,
            )
            counts[phase] = result["checks"]
        counts.update(await exchange(page, coverage, directory))
        counts["sqlite"] = await sqlite_exchange(page, coverage, directory)
        counts["window"] = await check_window(page, coverage)
        print(
            f"Chromium {browser.version}, installed beaver-db {version('beaver-db')}: "
            f"{sum(counts.values())} assertions {counts}"
        )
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
