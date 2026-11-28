"""Async Beaver dictionary migration experiment."""
import asyncio
import json
from contextlib import asynccontextmanager
from contextvars import ContextVar

from ._native import open_db


class AsyncBeaverDB:
    def __init__(self, db_path):
        self.path = str(db_path)
        self._db = None
        self._active = ContextVar("beaver_transaction", default=None)

    async def connect(self):
        if self._db is None:
            self._db = await open_db(self.path)
        return self

    async def close(self):
        self._db = None

    async def __aenter__(self):
        return await self.connect()

    async def __aexit__(self, *args):
        await self.close()

    def dict(self, name):
        return Dictionary(self, name)

    def _session(self):
        active = self._active.get()
        if active and active[0] is asyncio.current_task():
            return active[1]
        return None

    @asynccontextmanager
    async def transaction(self, *, timeout=None, write=True):
        if self._session() is not None:
            yield
            return
        async with asyncio.timeout(timeout):
            tx = await self._db.session(write)
        token = self._active.set((asyncio.current_task(), tx))
        try:
            yield
        except BaseException:
            await asyncio.shield(tx.finish(False))
            raise
        else:
            await tx.finish(True)
        finally:
            self._active.reset(token)

    async def _call(self, *args):
        tx = self._session()
        if tx is not None:
            return await tx.call(*args)
        tx = await self._db.session(None)
        try:
            return await tx.call(*args)
        finally:
            await tx.finish(False)


class Dictionary:
    def __init__(self, db, name):
        self.db, self.name = db, name

    async def _call(self, op, key="", value=None, ttl=None):
        if not isinstance(key, str):
            raise TypeError("key must be a string")
        raw = await self.db._call(op, self.name, key, json.dumps(value, allow_nan=False), ttl)
        return json.loads(raw)

    async def set(self, key, value, ttl_seconds=None):
        await self._call("set", key, value, ttl_seconds)

    async def get(self, key):
        return await self._call("get", key)

    async def fetch(self, key, default=None):
        return await self._call("fetch", key, default)

    async def pop(self, key, default=None):
        return await self._call("pop", key, default)

    async def delete(self, key):
        await self._call("delete", key)

    async def count(self):
        return await self._call("count")

    async def contains(self, key):
        return await self._call("contains", key)

    async def clear(self):
        await self._call("clear")

    @asynccontextmanager
    async def batched(self):
        batch = Batch()
        yield batch
        await self._call("batch", value=batch.entries)

    async def items(self):
        for k, v in await self._call("items"):
            yield k, v

    async def keys(self):
        async for key, _ in self.items():
            yield key

    async def values(self):
        async for _, value in self.items():
            yield value

    def __aiter__(self):
        return self.keys()

class Batch:
    def __init__(self):
        self.entries = []

    def set(self, key, value, ttl_seconds=None):
        if not isinstance(key, str):
            raise TypeError("key must be a string")
        if ttl_seconds is not None and ttl_seconds <= 0:
            raise ValueError("ttl_seconds must be positive")
        self.entries.append((key, json.loads(json.dumps(value, allow_nan=False)), ttl_seconds))

    def __setitem__(self, key, value):
        self.set(key, value)
