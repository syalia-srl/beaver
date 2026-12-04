"""Compare installed Beaver 2.5.0 with the installed native wheel.

The released oracle runs in its own interpreter (``BEAVER_25_PYTHON`` or
``REFERENCE_PYTHON``) and returns JSON. This process is the candidate wheel;
it must not have beaver-db 2.5 installed. Both sides assert the distribution
and module path they loaded, so one interpreter cannot stand in for the other.
"""

import argparse
import asyncio
import json
import os
import subprocess
from importlib.metadata import version
from math import isclose
from pathlib import Path
from tempfile import TemporaryDirectory

import beaver
from pydantic import BaseModel


class Metadata(BaseModel):
    tag: str
    rank: int


QUERY = [1.0, 0.0]
ROWS = [
    ("nearest", [2.0, 0.0], Metadata(tag="red", rank=9)),
    ("best-blue", [2.0, 2.0], Metadata(tag="blue", rank=3)),
    ("orthogonal", [0.0, 3.0], Metadata(tag="blue", rank=2)),
    ("opposite", [-4.0, 0.0], Metadata(tag="blue", rank=1)),
    ("no-metadata", [1.0, -0.5], None),
]
CASES = {
    "unrestricted": (
        None,
        [],
        5,
        ["nearest", "no-metadata", "best-blue", "orthogonal", "opposite"],
    ),
    "whitelist": (
        ["opposite", "missing", "orthogonal", "orthogonal"],
        [],
        5,
        ["orthogonal", "opposite"],
    ),
    "empty whitelist": ([], [], 3, []),
    "empty whitelist with filter": ([], [("tag", "==", "blue")], 3, []),
    "missing whitelist": (["missing"], [], 3, []),
    "metadata": (None, [("tag", "==", "blue")], 2, ["best-blue", "orthogonal"]),
    "combined top-k": (
        ["missing", "nearest", "opposite", "orthogonal"],
        [("tag", "==", "blue"), ("rank", ">=", 1)],
        1,
        ["orthogonal"],
    ),
    "missing field": (None, [("absent", "!=", "value")], 2, []),
    "disjoint": (["nearest"], [("tag", "==", "blue")], 2, []),
    "zero k": (None, [], 0, []),
}


def identity(impl):
    installed = version("beaver-db")
    location = Path(beaver.__file__).resolve()
    assert "site-packages" in location.parts, location
    assert "spike/dict/python" not in str(location), location
    if impl == "25":
        assert installed == "2.5.0", installed
    else:
        assert installed != "2.5.0", installed
    return {"beaver-db": installed, "module": str(location)}


def item(result):
    return {
        "id": result.id,
        "vector": result.vector,
        "metadata": result.metadata.model_dump() if result.metadata else None,
        "score": result.score,
    }


async def seed(vectors):
    for key, vector, metadata in ROWS:
        await vectors.set(key, vector, metadata)


async def cases(vectors, make_filter, near):
    results = {}
    for name, (ids, specs, k, expected) in CASES.items():
        results[name] = [
            item(hit)
            for hit in await near(k, ids, [make_filter(*spec) for spec in specs])
        ]
        assert [hit["id"] for hit in results[name]] == expected, (name, results[name])
    results["get"] = [item(await vectors.get("orthogonal"))]
    try:
        await vectors.get("missing")
    except KeyError:
        pass
    else:
        raise AssertionError("missing get did not raise KeyError")
    return results


async def released(path):
    from beaver.queries import Filter
    from beaver.vectors import euclid

    async with beaver.AsyncBeaverDB(path) as db:
        vectors = db.vectors("items", Metadata)
        await seed(vectors)

        async def near(k, ids, filters):
            return await vectors.near(QUERY, k, ids, filters, method="exact")

        results = await cases(vectors, Filter, near)
        assert not await db.vectors("absent").near(QUERY, method="exact")
        orthogonal = ["orthogonal", "missing"]
        for method in ("exact", "lsh"):
            hits = await vectors.near(
                QUERY, 1, orthogonal, [Filter("tag", "==", "blue")], method=method
            )
            assert [item(hit) for hit in hits] == [results["unrestricted"][3]]
            assert not await vectors.near(QUERY, candidate_ids=[], method=method)
        results["euclid"] = [
            item(hit)
            for hit in await vectors.near(
                QUERY, candidate_ids=orthogonal, metric=euclid, method="exact"
            )
        ]
    assert results["get"][0]["score"] == 0
    assert [results["unrestricted"][i]["score"] for i in (0, 3, 4)] == [0, 0.5, 1]
    return results


async def released_score_order(root):
    from beaver.queries import q as released_q
    from beaver.vectors import euclid

    rows = [("aligned", [2e-5, 0]), ("tilted", [1, 1])]
    metadata = Metadata(tag="keep", rank=1)
    ids = ["tilted", "aligned"]
    oracle = []
    async with beaver.AsyncBeaverDB(root / "score-reference.db") as old:
        vectors = old.vectors("scores", Metadata)
        for id_, vector in rows:
            await vectors.set(id_, vector, metadata)
        for query, order in [(1e-5, ids), (1.0, list(reversed(ids)))]:
            for restricted in (False, True):
                for k in (1, 2):
                    hits = await vectors.near(
                        [query, 0],
                        k,
                        ids if restricted else None,
                        [released_q().tag == "keep"] if restricted else [],
                        method="exact",
                    )
                    assert [hit.id for hit in hits] == order[:k]
                    oracle.append(
                        {
                            "query": query,
                            "restricted": restricted,
                            "k": k,
                            "hits": [item(hit) for hit in hits],
                        }
                    )
        await vectors.set("zero", [0, 0], metadata)
        legacy_zero = await vectors.near([1e-5, 0], 1, ["zero"], method="exact")
        zero_query = await vectors.near([0, 0], 3, method="exact")
        assert len(zero_query) == 3 and all(hit.score == 0.5 for hit in zero_query)
        assert legacy_zero[0].score == 0.5
        euclidean = [
            item(hit)
            for hit in await vectors.near([0, 0], 2, metric=euclid, method="exact")
        ]
        assert [hit["id"] for hit in euclidean] == ["zero", "aligned"]
    return {
        "oracle": oracle,
        "legacy_zero": item(legacy_zero[0]),
        "euclidean": euclidean,
    }


async def released_broad(root):
    from beaver.queries import q as released_q

    dims = 16_384
    query = [1.0, 0.0] + [0.0] * (dims - 2)
    whitelist = [f"v{i:02}" for i in range(1, 80)] + ["missing"]
    async with beaver.AsyncBeaverDB(root / "broad-reference.db") as old:
        vectors = old.vectors("broad", Metadata)
        for i in range(80):
            id_ = f"v{i:02}"
            vector = [1.0, (i + 1) / 32] + query[2:]
            metadata = Metadata(tag="red" if i % 11 == 1 else "blue", rank=i)
            await vectors.set(id_, vector, metadata)
        hits = await vectors.near(
            query, 3, whitelist, [released_q().tag == "blue"], method="exact"
        )
        fallback = await vectors.near(
            query, 80, whitelist, [released_q().tag == "blue"], method="exact"
        )
    return {
        "hits": [item(hit) for hit in hits],
        "hits_ids": [hit.id for hit in hits],
        "fallback": [item(hit) for hit in fallback],
        "fallback_ids": [hit.id for hit in fallback],
    }


async def released_write_items(path):
    from beaver.queries import Filter

    ids = ["discarded", "orthogonal", "released"]
    async with beaver.AsyncBeaverDB(path) as old:
        writer = old.vectors("items", Metadata)
        await writer.set("released", [4.0, 1.0], Metadata(tag="blue", rank=4))
        await writer.delete("best-blue")
        hits = await writer.near(
            QUERY, 1, ids, [Filter("tag", "==", "blue")], method="exact"
        )
    return {"hits": [item(hit) for hit in hits]}


def released_python():
    return os.environ.get("BEAVER_25_PYTHON") or os.environ.get("REFERENCE_PYTHON")


def run_released(mode, root, path=None):
    python = released_python()
    if python is None:
        raise SystemExit("set BEAVER_25_PYTHON or REFERENCE_PYTHON to beaver-db==2.5.0")
    out = Path(root) / f"25-{mode}.json"
    command = [
        python,
        "-E",
        "-s",
        __file__,
        "--impl",
        "25",
        "--mode",
        mode,
        "--root",
        str(root),
        "--out",
        str(out),
    ]
    if path is not None:
        command += ["--path", str(path)]
    completed = subprocess.run(command, capture_output=True, text=True)
    if completed.returncode != 0:
        raise AssertionError(
            f"released {mode} failed: {completed.stdout}\n{completed.stderr}"
        )
    return json.loads(out.read_text())


async def native(path, graph, oracle, released_write):
    import beaver
    from beaver.queries import Filter, q

    async with beaver.AsyncBeaverDB(path) as db:
        vectors = db.vectors("items", Metadata, exact_bytes=1 if graph else None)

        async def near(k, ids, filters):
            hits, stats = await vectors.near(QUERY, k, ids, filters)
            if graph and k and ids is None and not filters:
                assert not stats["exact"] and stats["visited"] > 0, stats
            for hit in hits:
                assert isclose(hit.distance / 2, hit.score, abs_tol=1e-6), hit
            return hits

        await seed(vectors)
        if graph:
            await vectors.create_index()
        found = await cases(vectors, Filter, near)
        euclidean = db.vectors("euclid", Metadata, metric="euclid")
        await euclidean.set("orthogonal", [0.0, 3.0], Metadata(tag="blue", rank=2))
        hits, _ = await euclidean.near(QUERY)
        found["euclid"] = [item(hit) for hit in hits]
        assert hits[0].score == hits[0].distance
        for name, rows in oracle.items():
            actual = found[name]
            assert len(actual) == len(rows), (name, actual, rows)
            for want, got in zip(rows, actual, strict=True):
                assert isclose(got["score"], want["score"], abs_tol=1e-6), (
                    name,
                    got,
                    want,
                )
                assert got | {"score": want["score"]} == want, (name, got, want)
        assert not (await db.vectors("absent").near(QUERY))[0]
        ip = db.vectors("ip", metric="ip")
        await ip.set("positive-dot", [3.0, 0.0])
        ip_hit = (await ip.near(QUERY))[0][0]
        assert ip_hit.distance == -3 and ip_hit.score == 0

        filters = [q().tag == "blue"]
        ids = ["discarded", "orthogonal", "released"]
        try:
            async with db.transaction():
                await vectors.set("discarded", QUERY, Metadata(tag="blue", rank=3))
                assert (await near(1, ids, filters))[0].id == "discarded"
                assert (await near(1, None, filters))[0].id == "discarded"
                raise RuntimeError("rollback")
        except RuntimeError as error:
            assert str(error) == "rollback"
        assert (await near(1, ids, filters))[0].id == "orthogonal"
        # Prime the real unfiltered cache before the 2.5 process writes.
        assert len(await near(10, None, [])) == 5
        released_hits = await released_write(path)
        hits, stats = await vectors.near(QUERY, 1, ids, filters)
        assert len(hits) == len(released_hits) == 1
        current, reference = item(hits[0]), released_hits[0]
        assert isclose(current["score"], reference["score"], abs_tol=1e-6)
        assert current | {"score": reference["score"]} == reference
        all_hits, all_stats = await vectors.near(QUERY, 10)
        assert {hit.id for hit in all_hits} == {
            "nearest",
            "no-metadata",
            "orthogonal",
            "opposite",
            "released",
        }
        assert all_stats["exact"]
        found["released process write"] = {
            "hits": [item(hit) for hit in hits],
            "exact": stats["exact"],
        }
    return found


async def broad_graph(native_path, expectations):
    import beaver
    from beaver.queries import q

    dims = 16_384
    query = [1.0, 0.0] + [0.0] * (dims - 2)
    whitelist = [f"v{i:02}" for i in range(1, 80)] + ["missing"]
    async with beaver.AsyncBeaverDB(native_path) as current:
        vectors = current.vectors("broad", Metadata, exact_bytes=1)
        for i in range(80):
            id_ = f"v{i:02}"
            vector = [1.0, (i + 1) / 32] + query[2:]
            metadata = Metadata(tag="red" if i % 11 == 1 else "blue", rank=i)
            await vectors.set(id_, vector, metadata)
        await vectors.create_index()
        exact, exact_stats = await vectors.near(
            query, 3, whitelist, [q().tag == "blue"], exact=True
        )
        graph, graph_stats = await vectors.near(
            query, 3, whitelist, [q().tag == "blue"]
        )
        # The broad predicate qualifies for a walk but there are fewer than k
        # eligible rows, so the full eligible set must be scored by the fallback.
        fallback, fallback_stats = await vectors.near(
            query, 80, whitelist, [q().tag == "blue"]
        )
    assert fallback_stats["exact"] and fallback_stats["visited"] == len(fallback)
    assert [hit.id for hit in fallback] == expectations["fallback_ids"]
    for hit, expected in zip(fallback, expectations["fallback"], strict=True):
        assert isclose(hit.score, expected["score"], abs_tol=1e-6)
    assert exact_stats["exact"]
    assert not graph_stats["exact"] and graph_stats["filter_walk"], graph_stats
    assert [hit.id for hit in exact] == expectations["hits_ids"]
    for exact_hit, graph_hit, expected in zip(
        exact, graph, expectations["hits"], strict=True
    ):
        assert exact_hit == graph_hit
        actual = item(graph_hit)
        assert isclose(actual["score"], expected["score"], abs_tol=1e-6)
        assert actual | {"score": expected["score"]} == expected
    print(
        json.dumps(
            {
                "combined filtered graph walk": {
                    "ids": [hit.id for hit in graph],
                    "dimensions": dims,
                    "stats": graph_stats,
                    "full scan fallback rows": len(fallback),
                }
            },
            sort_keys=True,
        )
    )


async def score_order(root, released):
    import beaver
    from beaver.queries import q

    rows = [("aligned", [2e-5, 0]), ("tilted", [1, 1])]
    metadata = Metadata(tag="keep", rank=1)
    ids = ["tilted", "aligned"]

    async with beaver.AsyncBeaverDB(root / "score-reference.db") as db:
        legacy = db.vectors("scores", Metadata)
        for candidate_ids in (None, ["zero"]):
            hits, _ = await legacy.near([1e-5, 0], 3, candidate_ids, exact=True)
            assert (
                item(next(hit for hit in hits if hit.id == "zero"))
                == released["legacy_zero"]
            )

    async with beaver.AsyncBeaverDB(root / "score-native.db") as db:
        vectors = db.vectors("scores", Metadata, exact_bytes=1)
        for id_, vector in rows:
            await vectors.set(id_, vector, metadata)
        await vectors.create_index()
        for record in released["oracle"]:
            query = record["query"]
            restricted = record["restricted"]
            k = record["k"]
            expected = record["hits"]
            for exact in (True, False):
                hits, stats = await vectors.near(
                    [query, 0],
                    k,
                    ids if restricted else None,
                    [q().tag == "keep"] if restricted else [],
                    exact=exact,
                )
                assert stats["exact"] == (exact or restricted), stats
                assert len(hits) == len(expected)
                for hit, want in zip(hits, expected, strict=True):
                    actual = item(hit)
                    assert actual | {"score": want["score"]} == want, (
                        actual,
                        want,
                        stats,
                    )
                    assert isclose(actual["score"], want["score"], abs_tol=1e-6)
                    distance = 0 if hit.id == "aligned" else 0.29289323
                    assert isclose(hit.distance, distance, abs_tol=1e-6)
        for call in (lambda: vectors.set("zero", [0, 0]), lambda: vectors.near([0, 0])):
            try:
                await call()
            except ValueError as error:
                assert "nonzero vector" in str(error)
            else:
                raise AssertionError("native cosine validation accepted zero")

        euclidean_vectors = db.vectors("euclid", Metadata, metric="euclid")
        for id_, vector in rows + [("zero", [0, 0])]:
            await euclidean_vectors.set(id_, vector, metadata)
        hits, _ = await euclidean_vectors.near([0, 0], 2, exact=True)
        for hit, want in zip(hits, released["euclidean"], strict=True):
            assert item(hit) | {"score": want["score"]} == want
            assert hit.distance == hit.score
            assert isclose(hit.score, want["score"], abs_tol=1e-6)

        ip = db.vectors("ip-order", metric="ip")
        await ip.set("a", [1, 0])
        await ip.set("z", [2, 0])
        hits, _ = await ip.near([1, 0], 2, exact=True)
        assert [(hit.id, hit.distance, hit.score) for hit in hits] == [
            ("z", -2, 0),
            ("a", -1, 0),
        ]
    print(
        json.dumps(
            {
                "native score order": "16 queries matched, legacy zero and native metrics verified"
            }
        )
    )


async def released_side(root, mode, path=None):
    identity("25")
    if mode == "released":
        return await released(root / "reference.db")
    if mode == "score":
        return await released_score_order(root)
    if mode == "broad":
        return await released_broad(root)
    if mode == "write-items":
        return await released_write_items(path)
    raise SystemExit(f"unknown mode {mode!r}")


async def main(root, mode, path, out):
    if mode is not None:
        document = await released_side(root, mode, path)
    else:
        identity("30")
        oracle = run_released("released", root)
        print(json.dumps({"beaver-db 2.5.0": oracle}, sort_keys=True), flush=True)
        score = run_released("score", root)
        broad = run_released("broad", root)
        for graph in (False, True):
            results = await native(
                root / f"native-{graph}.db",
                graph,
                oracle,
                lambda target: run_released("write-items", root, target)["hits"],
            )
            print(
                json.dumps(
                    {"native graph tier" if graph else "native exact tier": results},
                    sort_keys=True,
                )
            )
        await broad_graph(root / "broad-native.db", broad)
        await score_order(root, score)
        return
    text = json.dumps(document, sort_keys=True)
    if out is not None:
        Path(out).write_text(text + "\n")
    else:
        print(text)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--impl", choices=("25", "30"))
    parser.add_argument(
        "--mode",
        choices=("released", "score", "broad", "write-items"),
    )
    parser.add_argument("--root", type=Path)
    parser.add_argument("--path", type=Path)
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    if args.impl == "25":
        asyncio.run(main(args.root, args.mode, args.path, args.out))
    else:
        with TemporaryDirectory() as temp:
            asyncio.run(main(Path(temp), None, None, None))
