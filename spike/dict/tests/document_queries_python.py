"""Run the common fixture using an installed wheel, outside the source tree."""

import asyncio
import json
import sqlite3
import sys
from importlib.metadata import version
from pathlib import Path


async def main():
    lane, fixture_path = sys.argv[1:]
    if lane == "25":
        from beaver import AsyncBeaverDB
        from beaver.queries import Filter

        assert version("beaver-db") == "2.5.0"
        errors = {"fts": sqlite3.OperationalError, "sqlite": sqlite3.OperationalError}
    else:
        from beaver_spike import AsyncBeaverDB
        from beaver_spike.queries import Filter

        errors = {"fts": ValueError, "sqlite": RuntimeError}

    fixture = json.loads(Path(fixture_path).read_text())
    path = f"documents-{lane}.db"
    async with AsyncBeaverDB(path) as db:
        docs = db.docs("notes")
        for key, body in fixture["rows"].items():
            await docs.index(id=key, body=body, fts=True, fuzzy=True)
    output = {}
    async with AsyncBeaverDB(path) as db:
        docs = db.docs("notes")
        for name, spec in fixture["queries"].items():
            query = docs.query()
            if "fts" in spec:
                query.fts(spec["fts"], on=spec.get("on"))
            if "fuzzy" in spec:
                query.fuzzy(spec["fuzzy"])
            query.where(*(Filter(*args) for args in spec.get("filters", [])))
            for field, order in spec.get("sort", []):
                query.sort(**{field: order})
            if "limit" in spec:
                query.limit(spec["limit"])
            if "offset" in spec:
                query.offset(spec["offset"])
            if spec.get("error"):
                error_type = errors[spec["error"]]
                try:
                    await query.execute()
                except error_type as error:
                    output[name] = {"error": type(error).__name__}
                else:
                    raise AssertionError(f"{name} did not raise {error_type.__name__}")
            else:
                output[name] = [row.model_dump() for row in await query.execute()]
    print(json.dumps(output))


if __name__ == "__main__":
    asyncio.run(main())
