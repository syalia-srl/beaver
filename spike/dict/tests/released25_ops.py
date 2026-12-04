"""Released-side operations for the differential tests.

Every command runs in the interpreter with the installed ``beaver-db==2.5.0``;
the candidate owns ``beaver`` in its own process. Each command proves the
distribution and module path before touching a file, so a candidate process or
a source checkout cannot stand in for the released oracle.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import json
import pathlib
import sqlite3
import sys
from contextlib import closing
from importlib.metadata import version

SECRET = "correct horse battery staple"


def identity(module) -> None:
    assert version("beaver-db") == "2.5.0", version("beaver-db")
    location = pathlib.Path(module.__file__).resolve()
    assert "site-packages" in location.parts, location
    assert "spike/dict/python" not in str(location), location


def tables(path: str) -> list[str]:
    with closing(sqlite3.connect(path)) as connection:
        return sorted(
            name
            for (name,) in connection.execute(
                "SELECT name FROM sqlite_schema WHERE type='table'"
            )
        )


async def vector_legacy(path: str, vector: list[float]) -> dict:
    import beaver

    identity(beaver)
    async with beaver.AsyncBeaverDB(path, read_only=True) as db:
        assert (await db.vectors("native").near(vector, method="exact"))[0].id == (
            "motor"
        )
    async with beaver.AsyncBeaverDB(path) as db:
        await db.vectors("legacy").set("released", vector)
        assert (await db.vectors("legacy").near(vector, method="lsh"))[0].id == (
            "released"
        )
    return {"tables": tables(path)}


async def vector_read(path: str, vector: list[float]) -> dict:
    import beaver

    identity(beaver)
    async with beaver.AsyncBeaverDB(path) as db:
        assert (await db.vectors("legacy").near(vector, method="lsh"))[0].id == (
            "released"
        )
    async with beaver.AsyncBeaverDB(path, read_only=True) as db:
        assert (await db.vectors("legacy").near(vector, method="exact"))[0].id == (
            "released"
        )
        assert (await db.vectors("native").near(vector, method="exact"))[0].id == (
            "motor"
        )
    return {"tables": tables(path)}


async def vector_shared(path: str, vector: list[float]) -> dict:
    import beaver
    from pydantic import BaseModel

    identity(beaver)

    class Metadata(BaseModel):
        label: str

    async with beaver.AsyncBeaverDB(path) as db:
        await db.vectors("shared", Metadata).set("a", vector, Metadata(label="first"))
    return {"tables": tables(path)}


async def vector_shared_write(path: str, vector: list[float]) -> dict:
    import beaver
    from pydantic import BaseModel

    identity(beaver)

    class Metadata(BaseModel):
        label: str

    async with beaver.AsyncBeaverDB(path) as db:
        shared = db.vectors("shared", Metadata)
        await shared.set("b", vector, Metadata(label="second"))
        for method in ("exact", "lsh"):
            assert {
                hit.id for hit in await shared.near(vector, k=10, method=method)
            } == {"a", "b"}
        assert (await db.vectors("native-only").near(vector, method="exact"))[
            0
        ].id == "motor"
    return {"ok": True}


async def readonly_build(path: str) -> dict:
    import beaver

    identity(beaver)
    db = await beaver.AsyncBeaverDB(path).connect()
    try:
        await db.dict("legacy").set("k", {"n": 1})
        await db.dict("accounts", secret=SECRET).set("ben", {"role": "admin"})
        await db.list("thread").push("first")
        await db.sketch("seen", capacity=1000, error_rate=0.01).add("member")
    finally:
        await db.close()
    return {"tables": tables(path)}


async def sketch_precision_build(path: str) -> dict:
    """A real 2.5 payload whose float32 narrowing moves the Bloom size.

    At this capacity and rate, 2.5's float64 formulas choose 11,575,442 filter
    bits, while narrowing the rate to float32 chooses 11,575,441. The byte
    length is the same, so a reader that narrows first accepts the payload and
    silently changes every probe modulo.
    """

    import beaver

    identity(beaver)
    db = await beaver.AsyncBeaverDB(path).connect()
    try:
        await db.sketch(
            "precision",
            capacity=1_088_388,
            error_rate=0.006037231887142286,
        ).add("precision-member")
    finally:
        await db.close()
    return {"tables": tables(path)}


async def secret_bridge(request: dict) -> dict:
    import beaver
    import beaver.security
    from pydantic import create_model

    identity(beaver)
    secret = request["secret"]
    released = create_model("Released", password=(beaver.Secret, ...))
    old = released(password=beaver.Secret(secret))
    assert (old.password == "\ud800") is False
    accepted = released.model_validate_json(request["candidate_json"]).password
    assert accepted == secret
    salt = base64.b64decode(request["salt_b64"])
    cipher = beaver.security.Cipher(secret, salt)
    assert cipher.decrypt(base64.b64decode(request["candidate_cipher_b64"])) == (
        b"fixture"
    )
    return {
        "released_json": old.model_dump_json(),
        "released_cipher_b64": base64.b64encode(cipher.encrypt(b"fixture")).decode(),
        "accepted_candidate_json": True,
    }


async def failed_projection(path: str) -> dict:
    import beaver
    from beaver.indexing import UnindexableFieldError

    identity(beaver)
    async with beaver.AsyncBeaverDB(path) as db:
        audit = db.log("audit", indexed=["details.actor"])
        try:
            await audit.log({"details": {"actor": []}}, timestamp=2.0)
        except UnindexableFieldError as error:
            assert isinstance(error, TypeError)
        else:
            raise AssertionError("2.5 accepted an unindexable field")
        assert await audit.count() == 0
    async with beaver.AsyncBeaverDB(path, read_only=True) as db:
        assert await db.indexes() == {}
    return {"ok": True}


async def sql_consumer(path: str) -> dict:
    import beaver

    identity(beaver)
    async with beaver.AsyncBeaverDB(path) as db:
        conn = db.connection
        async with conn.executescript("create table app(key text, value blob)") as cur:
            assert cur.rowcount == -1
        async with conn.executemany(
            "insert into app values (?, ?)", [("a", b"b")]
        ) as cur:
            assert cur.rowcount == 1
        await conn.commit()
        await conn.rollback()
        async with conn.cursor() as cur:
            await cur.execute("select key as Key, value from app")
            row = await cur.fetchone()
            assert row["KEY"] == "a"
            assert row["value"] == b"b"
        async with conn.execute("select count(*) from app") as cur:
            assert tuple(await cur.fetchone()) == (1,)
    return {"ok": True}


COMMANDS = {
    "vector-legacy": vector_legacy,
    "vector-read": vector_read,
    "vector-shared": vector_shared,
    "vector-shared-write": vector_shared_write,
    "readonly-build": readonly_build,
    "sketch-precision-build": sketch_precision_build,
    "failed-projection": failed_projection,
    "sql-consumer": sql_consumer,
}


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=sorted(COMMANDS) + ["secret-bridge"])
    parser.add_argument("path", nargs="?")
    parser.add_argument("payload", nargs="?")
    args = parser.parse_args()
    if args.command == "secret-bridge":
        request = json.loads(pathlib.Path(args.path).read_text())
        result = asyncio.run(secret_bridge(request))
    else:
        command = COMMANDS[args.command]
        if args.command.startswith("vector-"):
            result = asyncio.run(command(args.path, json.loads(args.payload)))
        elif args.command == "readonly-build":
            result = asyncio.run(command(args.path))
        else:
            result = asyncio.run(command(args.path))
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
