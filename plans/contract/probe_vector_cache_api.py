"""Compare vector rollback, search restrictions and result fields in installed packages."""

import argparse
import asyncio
import inspect
import json
from pathlib import Path
from tempfile import TemporaryDirectory

from pydantic import BaseModel


class Metadata(BaseModel):
    tag: str


async def probe(path, released):
    if released:
        import beaver as package
        from beaver.queries import q
    else:
        import beaver_spike as package

    async with package.AsyncBeaverDB(path) as db:
        typed = "model" in inspect.signature(db.vectors).parameters
        vectors = db.vectors("emb", Metadata) if typed else db.vectors("emb")
        for item, vector, tag in [
            ("kept", [0.0, 1.0], "blue"),
            ("near", [1.0, 0.0], "red"),
        ]:
            metadata = Metadata(tag=tag)
            await vectors.set(
                item, vector, metadata if typed else metadata.model_dump()
            )

        async def near(**kwargs):
            result = await vectors.near([1.0, 0.0], k=10, **kwargs)
            return result if released else result[0]

        before = await near()
        try:
            async with db.transaction():
                await vectors.set("discarded", [1.0, 0.0])
                inside = [hit.id for hit in await near()]
                raise RuntimeError("roll back")
        except RuntimeError as error:
            if str(error) != "roll back":
                raise
        after = [hit.id for hit in await near()]
        try:
            await vectors.get("discarded")
        except KeyError:
            discarded_get = "KeyError"
        else:
            discarded_get = "present"
        get = await vectors.get("kept")
        parameters = inspect.signature(vectors.near).parameters
        hit = next(hit for hit in before if hit.id == "kept")
        result = {
            "package": str(Path(package.__file__).resolve()),
            "inside": inside,
            "after": after,
            "count": await vectors.count(),
            "discarded_get": discarded_get,
            "get_type": type(get).__name__,
            "get_fields": [
                field
                for field in ("id", "vector", "metadata", "score")
                if hasattr(get, field)
            ],
            "get_score": getattr(get, "score", None),
            "get_vector": getattr(get, "vector", get),
            "near_hit_fields": [
                field
                for field in ("id", "vector", "metadata", "score", "distance")
                if hasattr(hit, field)
            ],
            "near_hit_vector": getattr(hit, "vector", None),
            "near_hit_metadata_type": type(hit.metadata).__name__,
            "score_or_distance": hit.score if hasattr(hit, "score") else hit.distance,
            "candidate_ids": "unavailable",
            "filters": "unavailable",
        }
        if "candidate_ids" in parameters:
            ids = ["kept"]
            result["candidate_ids"] = [hit.id for hit in await near(candidate_ids=ids)]
            result["empty_candidate_ids"] = [
                hit.id for hit in await near(candidate_ids=[])
            ]
        if "filters" in parameters:
            if not released:
                from beaver_spike.queries import q

            result["filters"] = [
                hit.id for hit in await near(filters=[q().tag == "blue"])
            ]
    print(json.dumps(result, indent=2))
    assert "discarded" in inside
    assert discarded_get == "KeyError" and result["count"] == 2
    assert after == [hit.id for hit in before]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--released", action="store_true", help="use installed Beaver 2.5"
    )
    args = parser.parse_args()
    with TemporaryDirectory() as root:
        asyncio.run(probe(Path(root) / "probe.db", args.released))
