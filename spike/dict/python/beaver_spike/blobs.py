"""Binary blob stores backed by the native Beaver engine."""

from __future__ import annotations

import asyncio
import json
from base64 import b64decode, b64encode
from typing import IO, TYPE_CHECKING, NamedTuple

if TYPE_CHECKING:
    from . import AsyncBeaverDB


class BlobItem(NamedTuple):
    """One stored blob: its key, its bytes and its optional JSON metadata."""

    key: str
    data: bytes
    metadata: dict | None


def _validate_format(format):
    if format not in ("json", "jsonl"):
        raise ValueError("format must be 'json' or 'jsonl'")


def _metadata(value):
    if value is None:
        return None
    return json.dumps(value)


def _read_records(fp, format):
    if format == "json":
        document = json.load(fp)
        if not isinstance(document, dict):
            raise ValueError("blob dump must be an object")
        records = document.get("items", [])
        if not isinstance(records, list):
            raise ValueError("blob dump requires an items array")
        return records
    return [json.loads(line) for line in fp if line.strip()]


def _entry(record):
    if not isinstance(record, dict) or "key" not in record:
        raise ValueError("blob entry requires a key")
    if record.get("payload") is None:
        raise ValueError(
            f"Cannot load blob {record.get('key')!r}: dump has no payload. "
            "Re-dump the source with payload=True to make it restorable."
        )
    raw = b64decode(record["payload"])
    metadata = record.get("metadata")
    return record["key"], raw, _metadata(metadata)


class AsyncBlobBatch:
    """Buffer writes and apply them in one transaction on exit."""

    def __init__(self, manager: AsyncBeaverBlob):
        self._manager = manager
        self._pending: list[tuple[str, bytes, str | None]] = []

    def put(self, key: str, data: bytes, metadata: dict | None = None) -> None:
        if not isinstance(data, bytes):
            raise TypeError("Blob data must be bytes.")
        self._pending.append((key, data, _metadata(metadata)))

    async def __aenter__(self) -> AsyncBlobBatch:
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb) -> None:
        if exc_type is not None or not self._pending:
            return
        pending, self._pending = self._pending, []
        await self._manager._handle().load_raw("append", pending)


class AsyncBeaverBlob:
    """A persistent key-value store of bytes with optional JSON metadata."""

    def __init__(self, name: str, db: AsyncBeaverDB):
        if not isinstance(name, str):
            raise TypeError("name must be a string")
        if not name:
            raise ValueError("blob store name must be nonempty")
        self._name = name
        self._db = db

    def _handle(self):
        native = self._db._connected()
        scope = self._db._scopes.get(asyncio.current_task())
        return (native if scope is None else scope.tx).blob(self._name)

    async def put(self, key: str, data: bytes, metadata: dict | None = None) -> None:
        """Store bytes under a key, replacing any previous value."""
        if not isinstance(data, bytes):
            raise TypeError("Blob data must be bytes.")
        await self._handle().put_raw(key, data, _metadata(metadata))

    async def fetch(self, key: str) -> BlobItem:
        """Return the whole blob, metadata included. Raises KeyError if missing."""
        key, data, metadata = await self._handle().fetch_raw(key)
        return BlobItem(key, data, None if metadata is None else json.loads(metadata))

    async def get(self, key: str) -> bytes:
        """Return just the bytes. Raises KeyError if missing."""
        return await self._handle().get(key)

    async def __getitem__(self, key: str) -> bytes:
        return await self.get(key)

    async def set(self, key: str, data: bytes) -> None:
        """Store bytes without metadata."""
        if not isinstance(data, bytes):
            raise TypeError("Blob data must be bytes.")
        await self._handle().set_raw(key, data)

    async def __setitem__(self, key: str, data: bytes) -> None:
        await self.set(key, data)

    async def delete(self, key: str) -> None:
        """Remove one blob. Raises KeyError if missing."""
        await self._handle().delete(key)

    async def __delitem__(self, key: str) -> None:
        await self.delete(key)

    async def count(self) -> int:
        """Return the number of stored blobs."""
        return await self._handle().count()

    async def __len__(self) -> int:
        return await self.count()

    async def contains(self, key: str) -> bool:
        """Say whether a key exists."""
        return await self._handle().contains(key)

    async def __contains__(self, key: str) -> bool:
        return await self.contains(key)

    async def clear(self) -> None:
        """Remove every blob in this store."""
        await self._handle().clear()

    async def keys(self):
        """Iterate over one snapshot of the keys in insertion order."""
        for key in await self._handle().keys():
            yield key

    async def items(self):
        """Iterate over one snapshot of key and payload pairs."""
        for key, data in await self._handle().items():
            yield key, data

    async def __aiter__(self):
        for key in await self._handle().keys():
            yield key

    async def dump(
        self,
        fp: IO[str] | None = None,
        format: str = "json",
        indent: int = 2,
        *,
        payload: bool = False,
    ) -> dict | None:
        """Serialize the store. Binary data is base64 only when payload is set.

        JSONL always carries the payload because a metadata-only stream cannot
        be restored.
        """
        _validate_format(format)
        if format == "jsonl" and fp is None:
            raise ValueError("JSONL format requires fp.")
        carry = payload or format == "jsonl"
        rows = await self._handle().snapshot_raw()
        items = [
            {
                "key": key,
                "metadata": None if metadata is None else json.loads(metadata),
                "size": len(data),
                "payload": b64encode(data).decode("utf-8") if carry else None,
            }
            for key, data, metadata in rows
        ]
        if format == "json":
            result = {
                "metadata": {
                    "type": "BlobStore",
                    "name": self._name,
                    "count": len(items),
                },
                "items": items,
            }
            if fp is None:
                return result
            json.dump(result, fp, indent=indent)
            return None
        for item in items:
            fp.write(json.dumps(item) + "\n")
        return None

    async def load(
        self, fp: IO[str], format: str = "json", strategy: str = "overwrite"
    ) -> None:
        """Load a dump atomically. Every record must carry its payload."""
        _validate_format(format)
        if strategy not in ("append", "overwrite"):
            raise ValueError("strategy must be 'append' or 'overwrite'")
        records = await asyncio.to_thread(_read_records, fp, format)
        items = [_entry(record) for record in records]
        await self._handle().load_raw(strategy, items)

    def batched(self) -> AsyncBlobBatch:
        """Buffer writes and flush them in one transaction."""
        return AsyncBlobBatch(self)
