"""Exercise the browser vector client in Chromium.

The shared core and the Python binding have their own suites; this checks the
surface the JavaScript wrapper adds: options, exact search, metadata, delete,
the transaction scope (including a manager reused through `tx.use`) and a
reopen over OPFS.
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
                    const w = new Worker('/tests/vectors_worker.js', {type: 'module'});
                    w.onmessage = e => {w.terminate(); resolve(e.data);};
                    w.onerror = e => {w.terminate(); reject(Error(e.message));};
                    w.postMessage({path});
                })""",
                        "/vectors-ops.db",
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
    assert result["count"] == 3, result
    assert result["got"] == {
        "id": "a",
        "vector": [1.0, 0.0],
        "metadata": {"kind": "a"},
        "score": 0.0,
    }, result
    assert result["hitIds"] == ["a", "c"], result
    assert result["firstDistance"] == 0.0, result
    assert result["firstMetadata"] == {"kind": "a"}, result
    assert result["nearExact"] is True, result
    assert result["config"]["dim"] == 2, result["config"]
    assert result["config"]["metric"] == "euclid", result["config"]
    assert result["config"]["exact_bytes"] == 1024, result["config"]
    assert result["stats"] == {
        "count": 3,
        "dim": 2,
        "metric": "euclid",
        "tier": "scan",
    }, result["stats"]
    assert result["afterDelete"] == 2, result
    assert result["missing"] == "MISSING_KEY", result
    assert result["blankName"] == "INVALID_DATA", result
    assert result["badMetric"] == "INVALID_DATA", result
    assert result["badVector"] == "INVALID_DATA", result
    assert result["cancelled"] == "CANCELLED", result
    assert result["committed"] == 1, result
    assert result["insideTransaction"] == 1, result
    assert result["rolledBack"] == 0, result
    assert result["scopedSurvives"] == [0.25, 0.75], result
    assert result["scopedRolledBack"] == 3, result
    assert result["cleared"] == 0, result
    assert result["persisted"] == [1.0, 2.0, 3.0], result
    assert result["persistedMetadata"] == {"note": "kept"}, result
    hit = [
        {
            "id": "orthogonal",
            "vector": [0, 3],
            "metadata": {"tag": "blue"},
            "score": 0.5,
            "distance": 1,
        }
    ]
    assert result["graphExact"] is False, result
    assert result["combined"] == hit, result
    assert result["combinedExact"] == hit, result
    assert result["empty"] == [], result
    assert result["pending"] == "discarded", result
    assert result["afterRollback"] == hit, result
    replacement_hits = [
        {
            "id": "a",
            "vector": [1, 0],
            "metadata": {"tag": "replaced"},
            "score": 0,
            "distance": 0,
        },
        {"id": "b", "vector": [0, 1], "metadata": None, "score": 0.5, "distance": 1},
    ]
    for key in ("replaced", "replacedExact", "replacedReopened"):
        assert result[key]["hits"] == replacement_hits, result[key]
        assert result[key]["stats"]["exact"] is (key == "replacedExact"), result[key]
    assert result["zeroErrors"] == ["INVALID_DATA", "INVALID_DATA"], result
    assert len(result["scoreOrders"]) == 16, result
    checked = 38
    for case in result["scoreOrders"]:
        query, search = case["query"], case["search"]
        expected = ["tilted", "aligned"] if query < 1 else ["aligned", "tilted"]
        assert [hit["id"] for hit in search["hits"]] == expected[: case["k"]], case
        assert search["stats"]["exact"] is (case["exact"] or case["restricted"]), case
        checked += 2
        for found in search["hits"]:
            if found["id"] == "aligned":
                distance = 0
                score = (1 - query * 2e-5 / (query * 2e-5 + 1e-10)) / 2
            else:
                distance = 0.29289323
                score = (1 - query / (query * 2**0.5 + 1e-10)) / 2
            assert abs(found["distance"] - distance) < 1e-6, case
            assert abs(found["score"] - score) < 1e-6, case
            checked += 2
    for case, (ef, recall, saturated, item_id) in zip(
        result["calibration"],
        [(1024, 0, True, "a00"), (16, 1, False, "z")],
        strict=True,
    ):
        points = {p["ef"]: p for p in case["curve"]["points"]}
        assert len(points) == 13
        assert all(p["recall"] == recall and p["sd"] == 0 for p in points.values())
        for mode, width in [("targeted", ef), ("plain", 64)]:
            samples = case["samples"]
            assert points[width]["samples"] == len(samples) == 4
            assert all(sample["exactId"] == "z" for sample in samples)
            overlap = 0
            for sample in samples:
                search = sample[mode]
                ids = {hit["id"] for hit in search["hits"]}
                assert ids == {item_id}
                overlap += sample["exactId"] in ids
                stats = search["stats"]
                assert stats["exact"] is False and stats["ef"] == width
                assert (stats["recall"], stats["saturated"]) == (
                    (recall, saturated) if mode == "targeted" else (None, False)
                )
                checked += 3
            assert points[width]["recall"] == overlap / len(samples)
            checked += 3
        print("calibration", [(p["ef"], p["recall"]) for p in points.values()])
        print(
            f"target .95: {item_id}, ef={ef}, estimate={recall}, saturated={saturated}"
        )
        checked += 2
    return checked


if __name__ == "__main__":
    checked = verify(asyncio.run(run()))
    print(
        f"browser vector client: {checked} assertions over search, metadata, "
        "transactions and reopen"
    )
