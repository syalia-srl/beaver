"""Installed 2.5 differential for the manager lifecycle and factory cache.

The 3.0 wheel must behave like the released 2.5 manager base for the lifecycle,
the lock names and defaults, the no-op cache and ``dict.is_system``. Two rows
are deliberate differences and are asserted here so the old release is the
negative control:

* 2.5.0's factory cache keys only ``(cls, name)``; ``main`` and this wheel key
  the factory arguments too (issue #43).
* 2.5 lets a caller write the reserved system names; the 3.0 engine keeps them
  protected.

The lane is pinned to ``beaver-db==2.5.0`` by the wheel workflow. A run without
that exact release skips instead of silently comparing against a different one.
"""

import asyncio
import sqlite3
import sys

import pytest

import beaver_spike

beaver = pytest.importorskip("beaver")

pytestmark = pytest.mark.skipif(
    getattr(beaver, "__version__", None) != "2.5.0",
    reason="the differential lane needs the installed 2.5.0 release",
)

KINDS = {
    "dict": "dict",
    "list": "list",
    "queue": "queue",
    "log": "log",
    "blob": "blob",
    "docs": "documents",
    "vectors": "vectors",
    "sketch": "sketch",
    "graph": "graph",
    "channel": "channel",
    "events": "events",
}

FACTORIES = {
    "dict": lambda db, name: db.dict(name),
    "list": lambda db, name: db.list(name),
    "queue": lambda db, name: db.queue(name),
    "log": lambda db, name: db.log(name),
    "blob": lambda db, name: db.blob(name),
    "docs": lambda db, name: db.docs(name),
    "vectors": lambda db, name: db.vectors(name),
    "sketch": lambda db, name: db.sketch(name),
    "graph": lambda db, name: db.graph(name),
    "channel": lambda db, name: db.channel(name),
    "events": lambda db, name: db.events(name),
}


def waiter_rows(path, name):
    connection = sqlite3.connect(path)
    try:
        return connection.execute(
            "SELECT count(*) FROM __beaver_lock_waiters__ WHERE lock_name=?",
            (name,),
        ).fetchone()[0]
    finally:
        connection.close()


async def lifecycle(module, path, family):
    db = module.AsyncBeaverDB(str(path))
    await db.connect()
    try:
        manager = FACTORIES[family](db, "x")
        kind = KINDS[family]
        observed = {
            "locked_initial": manager.locked,
            "lock_name": manager._lock._lock_name,
            "internal_name": manager._internal_lock._lock_name,
            "lock_timeout": manager._lock._timeout,
            "lock_ttl": manager._lock._lock_ttl,
            "lock_poll": manager._lock._poll_interval,
            "internal_timeout": manager._internal_lock._timeout,
            "internal_ttl": manager._internal_lock._lock_ttl,
            "internal_poll": manager._internal_lock._poll_interval,
            "cache_type": type(manager.cache).__name__,
            "cache_stats": tuple(manager.cache.stats()),
        }
        observed["acquired"] = await manager.acquire()
        observed["locked_after"] = manager.locked
        observed["renewed"] = await manager.renew()
        await manager.release()
        observed["locked_released"] = manager.locked
        observed["rows_after_release"] = waiter_rows(path, f"__lock__{kind}__x")
        return observed
    finally:
        await db.close()


@pytest.mark.parametrize("family", sorted(FACTORIES))
@pytest.mark.asyncio
async def test_lifecycle_matches_installed_25(tmp_path, family):
    expected = await lifecycle(beaver, tmp_path / f"25-{family}.db", family)
    actual = await lifecycle(beaver_spike, tmp_path / f"30-{family}.db", family)
    assert actual == expected


@pytest.mark.asyncio
async def test_is_system_matches_installed_25(tmp_path):
    names = ["__metadata__", "__security__", "__beaver_event_registry__", "plain"]
    expected_db = beaver.AsyncBeaverDB(str(tmp_path / "25-system.db"))
    await expected_db.connect()
    actual_db = beaver_spike.AsyncBeaverDB(str(tmp_path / "30-system.db"))
    await actual_db.connect()
    try:
        expected = [expected_db.dict(name).is_system() for name in names]
        actual = [actual_db.dict(name).is_system() for name in names]
    finally:
        await expected_db.close()
        await actual_db.close()
    assert actual == expected == [True, True, True, False]


@pytest.mark.asyncio
async def test_reserved_names_are_the_documented_difference(tmp_path):
    old = beaver.AsyncBeaverDB(str(tmp_path / "25-reserved.db"))
    await old.connect()
    new = beaver_spike.AsyncBeaverDB(str(tmp_path / "30-reserved.db"))
    await new.connect()
    try:
        # 2.5 writes a reserved row. This is the unsafe behaviour the 3.0
        # engine deliberately refuses; is_system still matches.
        await old.dict("__metadata__").set("key", {"old": True})
        assert await old.dict("__metadata__").get("key") == {"old": True}

        with pytest.raises(ValueError, match="reserved"):
            await new.dict("__metadata__").set("key", {"new": True})
        with pytest.raises(ValueError, match="reserved"):
            await new.dict("__metadata__").get("key")
        assert new.dict("__metadata__").is_system() is True
    finally:
        await old.close()
        await new.close()


@pytest.mark.asyncio
async def test_factory_cache_is_the_documented_difference(tmp_path):
    old = beaver.AsyncBeaverDB(str(tmp_path / "25-factory.db"))
    await old.connect()
    new = beaver_spike.AsyncBeaverDB(str(tmp_path / "30-factory.db"))
    await new.connect()
    try:
        # Installed 2.5.0 keys only (cls, name), so the second shape silently
        # reuses the first manager. main fixed this after issue #43 and the
        # wheel follows main.
        assert old.dict("x", secret="a") is old.dict("x")
        assert new.dict("x", secret="a") is not new.dict("x")
        assert old.dict("x") is old.dict("x")
        assert new.dict("x") is new.dict("x")
    finally:
        await old.close()
        await new.close()


@pytest.mark.parametrize("kind", ["dict", "list", "queue", "expired_dict"])
@pytest.mark.asyncio
async def test_installed_25_process_and_wheel_share_manager_locks(tmp_path, kind):
    path = tmp_path / "shared.db"
    child = """
import asyncio
import sys
import beaver

async def main():
    async with beaver.AsyncBeaverDB(sys.argv[1]) as db:
        manager = getattr(db, sys.argv[2])("shared")
        async with manager, manager._internal_lock:
            print("ready", flush=True)
            await asyncio.wait_for(asyncio.to_thread(sys.stdin.readline), 10)

asyncio.run(main())
"""
    family = "dict" if kind == "expired_dict" else kind
    async with beaver_spike.AsyncBeaverDB(path) as db:
        manager = FACTORIES[family](db, "shared")
        if kind == "expired_dict":
            await manager.set("key", 1)
            with sqlite3.connect(path) as raw:
                raw.execute("UPDATE __beaver_dicts__ SET expires_at=1")
        operations = {
            "dict": lambda: manager.set("key", 1),
            "list": lambda: manager.push(1),
            "queue": lambda: manager.put(1, 0),
            "expired_dict": lambda: manager.fetch("key"),
        }
        process = await asyncio.create_subprocess_exec(
            sys.executable,
            "-c",
            child,
            str(path),
            family,
            cwd=tmp_path,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
        )
        mutation = None
        try:
            assert await asyncio.wait_for(process.stdout.readline(), 5) == b"ready\n"
            assert not await manager.acquire(block=False)
            assert not await manager.renew()
            mutation = asyncio.create_task(operations[kind]())
            internal = f"__internal_lock__{family}__shared"
            async with asyncio.timeout(2):
                while waiter_rows(path, internal) != 2:
                    assert not mutation.done()
                    await asyncio.sleep(0.01)
            if kind == "expired_dict":
                with sqlite3.connect(path) as raw:
                    assert raw.execute(
                        "SELECT count(*) FROM __beaver_dicts__"
                    ).fetchone() == (1,)
            else:
                assert await manager.count() == 0
        finally:
            process.stdin.close()
            assert await asyncio.wait_for(process.wait(), 12) == 0
            if mutation is not None:
                await asyncio.wait_for(mutation, 2)
        assert waiter_rows(path, internal) == 0
        if kind == "dict":
            assert await manager.get("key") == 1
        elif kind == "list":
            assert await manager.get(0) == 1
        elif kind == "queue":
            assert (await manager.get(False)).data == 1
        else:
            assert mutation.result() is None
            with sqlite3.connect(path) as raw:
                assert raw.execute(
                    "SELECT count(*) FROM __beaver_dicts__"
                ).fetchone() == (0,)
        assert await manager.acquire(block=False)
        await manager.release()
