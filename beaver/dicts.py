import base64
import json
import time
from typing import (
    IO,
    Any,
    TYPE_CHECKING,
)

from pydantic import BaseModel

from .api import expose, local_only
from .manager import AsyncBeaverBase, atomic, emits
from .security import Cipher
from .interfaces import IAsyncBeaverDict

if TYPE_CHECKING:
    from .core import AsyncBeaverDB


class AsyncDictBatch[T: BaseModel]:
    """Async context manager for buffered bulk writes to a dict.

    Buffers (key, serialized_value, expires_at) tuples on `set` / `__setitem__`,
    flushing them in a single `executemany` inside one transaction on exit.
    """

    def __init__(self, manager: "AsyncBeaverDict[T]"):
        self._manager = manager
        self._pending: list[tuple[str, str, str, float | None]] = []

    def set(self, key: str, value: T, ttl_seconds: float | None = None) -> None:
        expires_at = None
        if ttl_seconds is not None:
            if not isinstance(ttl_seconds, (int, float)) or ttl_seconds <= 0:
                raise ValueError("ttl_seconds must be a positive number.")
            expires_at = time.time() + ttl_seconds
        self._pending.append(
            (self._manager._name, key, self._manager._serialize(value), expires_at)
        )

    def __setitem__(self, key: str, value: T) -> None:
        self.set(key, value)

    async def __aenter__(self) -> "AsyncDictBatch[T]":
        await self._manager._ensure_security()
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb) -> None:
        if exc_type is not None or not self._pending:
            return
        async with self._manager._internal_lock:
            async with self._manager._db.transaction():
                await self._manager.connection.executemany(
                    """
                    INSERT OR REPLACE INTO __beaver_dicts__
                    (dict_name, key, value, expires_at)
                    VALUES (?, ?, ?, ?)
                    """,
                    self._pending,
                )
        self._pending.clear()


class AsyncBeaverDict[T: BaseModel](AsyncBeaverBase[T], IAsyncBeaverDict[T]):
    """
    A wrapper providing a Pythonic interface to a dictionary in the database.
    Refactored for Async-First architecture (v2.0).
    """

    def __init__(
        self,
        name: str,
        db: "AsyncBeaverDB",
        model: type[T] | None = None,
        secret: str | None = None,
    ):
        super().__init__(name, db, model)
        self._cipher: Cipher | None = None
        self._secret_arg = secret
        self._security_checked = False

    async def _init(self):
        """Async initialization hook."""
        await self._ensure_security()

    async def _ensure_security(self):
        """Read the security metadata once and load the cipher, if any.

        The check runs even when no secret was given, so reading an encrypted
        dictionary without one raises the named error instead of handing
        ciphertext to ``json.loads`` (issue #45).
        """
        if self._security_checked:
            return
        await self._setup_security(self._secret_arg)
        self._security_checked = True

    def is_system(self):
        return self._name in [
            "__metadata__",
            "__security__",
            "__beaver_event_registry__",
        ]

    async def _setup_security(self, secret: str | None):
        """
        Initializes the encryption cipher.
        Reads directly from the internal __beaver_dicts__ table to avoid recursion.
        """
        if self._name == "__security__":
            if secret:
                raise ValueError(
                    "The internal '__security__' dictionary cannot be encrypted."
                )
            return

        cursor = await self.connection.execute(
            "SELECT value FROM __beaver_dicts__ WHERE dict_name = ? AND key = ?",
            ("__security__", self._name),
        )
        row = await cursor.fetchone()
        metadata = json.loads(row["value"]) if row else None

        if secret is None:
            if metadata:
                raise ValueError(
                    f"Dictionary '{self._name}' is encrypted. You must provide a secret to open it."
                )
            return

        if metadata:
            try:
                salt = base64.b64decode(metadata["salt"])
                verifier_encrypted = base64.b64decode(metadata["verifier"])
            except (KeyError, TypeError, ValueError):
                raise ValueError(
                    f"Corrupted security metadata for dictionary '{self._name}'."
                )

            cipher = Cipher(secret, salt=salt)

            try:
                decrypted = cipher.decrypt(verifier_encrypted)
                if decrypted != b"beaver-secure":
                    raise ValueError("Invalid secret.")
            except Exception:
                raise ValueError(f"Invalid secret for dictionary '{self._name}'.")

            self._cipher = cipher
        else:
            cipher = Cipher(secret)
            salt = cipher.salt
            verifier_encrypted = cipher.encrypt(b"beaver-secure")

            new_metadata = {
                "salt": base64.b64encode(salt).decode("utf-8"),
                "verifier": base64.b64encode(verifier_encrypted).decode("utf-8"),
                "created_at": time.time(),
            }

            await self.connection.execute(
                "INSERT OR REPLACE INTO __beaver_dicts__ (dict_name, key, value, expires_at) VALUES (?, ?, ?, ?)",
                ("__security__", self._name, json.dumps(new_metadata), None),
            )
            await self.connection.commit()
            self._cipher = cipher

    def _serialize(self, value: T) -> str:
        json_str = super()._serialize(value)
        if self._cipher:
            encrypted_bytes = self._cipher.encrypt(json_str.encode("utf-8"))
            return base64.urlsafe_b64encode(encrypted_bytes).decode("utf-8")
        return json_str

    def _deserialize(self, value: str) -> T:
        json_str = value
        if self._cipher:
            try:
                encrypted_bytes = base64.urlsafe_b64decode(value)
                json_str = self._cipher.decrypt(encrypted_bytes).decode("utf-8")
            except Exception as e:
                raise ValueError(
                    f"Failed to decrypt value in dictionary '{self._name}'."
                ) from e
        return super()._deserialize(json_str)

    # --- Core Async API ---

    @expose(
        path="/{key}",
        method="PUT",
        cli_name="set",
        cli_help="Set a value for a key.",
        body_param="value",
    )
    @emits("set", payload=lambda key, *args, **kwargs: dict(key=key))
    @atomic
    async def set(self, key: str, value: T, ttl_seconds: float | None = None):
        """Sets a value for a key."""
        await self._ensure_security()

        expires_at = None
        if ttl_seconds is not None:
            if not isinstance(ttl_seconds, (int, float)) or ttl_seconds <= 0:
                raise ValueError("ttl_seconds must be a positive number.")
            expires_at = time.time() + ttl_seconds

        serialized_value = self._serialize(value)

        await self.connection.execute(
            """
            INSERT OR REPLACE INTO __beaver_dicts__
            (dict_name, key, value, expires_at)
            VALUES (?, ?, ?, ?)
            """,
            (self._name, key, serialized_value, expires_at),
        )

    @expose(
        path="/{key}", method="GET", cli_name="get", cli_help="Get the value for a key."
    )
    async def get(self, key: str) -> T:
        """Retrieves a value for a key. Raises KeyError if missing or expired."""
        await self._ensure_security()

        async with self._db.transaction(write=False):
            cursor = await self.connection.execute(
                "SELECT value, expires_at FROM __beaver_dicts__ WHERE dict_name = ? AND key = ?",
                (self._name, key),
            )
            result = await cursor.fetchone()

        if result is None:
            raise KeyError(f"Key '{key}' not found in dictionary '{self._name}'")

        raw_value, expires_at = result["value"], result["expires_at"]

        if expires_at is not None and time.time() > expires_at:
            # Outside the read's transaction: the KeyError would roll this back.
            # A read-only open cannot delete, and should not: the row is stale
            # for this reader, still expired for the next writer.
            if not self._db.read_only:
                await self._delete_expired(key)
            raise KeyError(
                f"Key '{key}' not found in dictionary '{self._name}' (expired)"
            )

        return self._deserialize(raw_value)

    @atomic
    async def _delete_expired(self, key: str):
        await self.connection.execute(
            "DELETE FROM __beaver_dicts__ WHERE dict_name = ? AND key = ? AND expires_at < ?",
            (self._name, key, time.time()),
        )

    @expose(path="/{key}", method="DELETE", cli_name="delete", cli_help="Delete a key.")
    @emits("del", payload=lambda key, *args, **kwargs: dict(key=key))
    @atomic
    async def delete(self, key: str):
        """Deletes a key. Raises KeyError if missing."""
        cursor = await self.connection.execute(
            "DELETE FROM __beaver_dicts__ WHERE dict_name = ? AND key = ?",
            (self._name, key),
        )

        if cursor.rowcount == 0:
            raise KeyError(f"Key '{key}' not found in dictionary '{self._name}'")

    @expose(
        path="/{key}/fetch",
        method="GET",
        cli_name="fetch",
        cli_help="Get a key, returning a default if missing.",
    )
    async def fetch(self, key: str, default: Any = None) -> T | Any:
        try:
            return await self.get(key)
        except KeyError:
            return default

    @expose(
        path="/{key}/pop",
        method="POST",
        cli_name="pop",
        cli_help="Remove and return a key, or default if missing.",
        body_param="default",
    )
    @atomic
    async def pop(self, key: str, default: Any = None) -> T | Any:
        try:
            value = await self.get(key)
            await self.delete(key)
            return value
        except KeyError:
            return default

    @expose(
        path="/count",
        method="GET",
        cli_name="count",
        cli_help="Return the number of keys.",
    )
    async def count(self) -> int:
        cursor = await self.connection.execute(
            "SELECT COUNT(*) FROM __beaver_dicts__ WHERE dict_name = ?", (self._name,)
        )
        row = await cursor.fetchone()
        return row[0] if row else 0

    @expose(
        path="/{key}/contains",
        method="GET",
        cli_name="contains",
        cli_help="Check whether a key exists.",
    )
    async def contains(self, key: str) -> bool:
        cursor = await self.connection.execute(
            "SELECT 1 FROM __beaver_dicts__ WHERE dict_name = ? AND key = ? LIMIT 1",
            (self._name, key),
        )
        return await cursor.fetchone() is not None

    @expose(path="/clear", method="POST", cli_name="clear", cli_help="Remove all keys.")
    @emits("clear", payload=lambda *args, **kwargs: dict())
    @atomic
    async def clear(self):
        await self.connection.execute(
            "DELETE FROM __beaver_dicts__ WHERE dict_name = ?",
            (self._name,),
        )

    # --- Iterators (Async Generators) ---

    async def __aiter__(self):
        async for key in self.keys():
            yield key

    @local_only(
        "dict.keys() is only available on local databases (no streaming on the wire yet)"
    )
    async def keys(self):
        cursor = await self.connection.execute(
            "SELECT key FROM __beaver_dicts__ WHERE dict_name = ?", (self._name,)
        )
        async for row in cursor:
            yield row["key"]

    @local_only("dict.values() is only available on local databases")
    async def values(self):
        await self._ensure_security()
        cursor = await self.connection.execute(
            "SELECT value FROM __beaver_dicts__ WHERE dict_name = ?", (self._name,)
        )
        async for row in cursor:
            yield self._deserialize(row["value"])

    @local_only("dict.items() is only available on local databases")
    async def items(self):
        await self._ensure_security()
        cursor = await self.connection.execute(
            "SELECT key, value FROM __beaver_dicts__ WHERE dict_name = ?", (self._name,)
        )
        async for row in cursor:
            yield (row["key"], self._deserialize(row["value"]))

    async def _iter_dump_items(self):
        async for k, v in self.items():
            val = v
            if self._model and isinstance(v, BaseModel):
                val = json.loads(v.model_dump_json())
            yield {"key": k, "value": val}

    @local_only(
        "dict.dump() is only available on local databases (no chunked transfer yet)"
    )
    async def dump(
        self,
        fp: IO[str] | None = None,
        format: str = "json",
        indent: int = 2,
    ) -> dict | None:
        if format == "json":
            items = [item async for item in self._iter_dump_items()]
            dump_obj = {
                "metadata": {
                    "type": "Dict",
                    "name": self._name,
                    "count": len(items),
                    "encrypted": self._cipher is not None,
                },
                "items": items,
            }
            if fp:
                json.dump(dump_obj, fp, indent=indent)
                return None
            return dump_obj
        if format == "jsonl":
            if fp is None:
                raise ValueError("JSONL format requires fp.")
            async for item in self._iter_dump_items():
                fp.write(json.dumps(item) + "\n")
            return None
        raise ValueError(f"Unsupported format: {format!r}. Use 'json' or 'jsonl'.")

    @local_only(
        "dict.load() is only available on local databases (no chunked transfer yet)"
    )
    async def load(
        self,
        fp: IO[str],
        format: str = "json",
        strategy: str = "overwrite",
    ) -> None:
        """Loads items from a serialized dump (JSON or JSONL)."""
        if format not in ("json", "jsonl"):
            raise ValueError(f"Unsupported format: {format!r}. Use 'json' or 'jsonl'.")
        if strategy not in ("overwrite", "append"):
            raise ValueError(
                f"Unsupported strategy: {strategy!r}. Use 'overwrite' or 'append'."
            )

        if strategy == "overwrite":
            await self.clear()

        if format == "json":
            data = json.load(fp)
            for item in data.get("items", []):
                await self._load_item(item)
        else:  # jsonl
            for line in fp:
                line = line.strip()
                if not line:
                    continue
                await self._load_item(json.loads(line))

    async def _load_item(self, item: dict) -> None:
        await self.set(item["key"], item["value"])

    @local_only(
        "dict.batched() is only available on local databases (transactional session cannot cross HTTP)"
    )
    def batched(self) -> AsyncDictBatch[T]:
        """Returns an async context manager for buffered bulk writes."""
        return AsyncDictBatch(self)
