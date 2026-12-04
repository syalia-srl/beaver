"""Async remote client for the released dictionary surface, plus a sync facade.

The client speaks the 2.5 wire shape over ``httpx`` and uses the same explicit
operation table as the server. It never imports the native engine, never opens
a second local database, and refuses local-only methods with
:class:`beaver.errors.LocalOnlyError`.

    from beaver import connect

    async with connect("http://127.0.0.1:8000", sync=False, api_key="...") as db:
        await db.dict("settings").set("theme", "dark")
"""

from __future__ import annotations

import json
from typing import Any, ClassVar
from urllib.parse import quote

import httpx

from .api import DICT_BY_NAME, DICT_LOCAL_ONLY, DictOperation
from .errors import (
    BeaverRemoteError,
    ErrorEnvelope,
    LocalOnlyError,
    raise_from_envelope,
)

_MISSING = object()


def _model_value(model, value):
    """Rebuild a payload as the model the local manager would return."""
    if model is None or value is None:
        return value
    if isinstance(value, model):
        return value
    return model.model_validate(value)


def _typed_value(model, value, default=_MISSING):
    if default is not _MISSING and value == default:
        return default
    return _model_value(model, value)


class RemoteDict:
    """Remote proxy for :class:`beaver.AsyncBeaverDict`.

    Only the eight operations in :data:`beaver.api.DICT_OPERATIONS` exist over
    the wire. Iteration, dump/load and batched writes are local-only and say so
    instead of returning a partial result.
    """

    _LOCAL_ONLY: ClassVar[dict[str, str]] = DICT_LOCAL_ONLY

    def __init__(
        self,
        http: httpx.AsyncClient,
        name: str,
        model=None,
        secret: str | None = None,
    ):
        self._http = http
        self._name = name
        self._model = model
        # A secret never travels in a URL; the server reads this header.
        self._headers = {"X-Beaver-Secret": secret} if secret is not None else None

    async def _send(
        self,
        operation: str,
        *,
        key: str | None = None,
        body: dict[str, Any] | None = None,
        query: dict[str, Any] | None = None,
    ):
        op: DictOperation = DICT_BY_NAME[operation]
        path = op.path
        if "key" in op.path_fields:
            if key is None:
                raise ValueError(f"dict.{operation}() requires a key")
            path = path.replace("{key}", quote(key, safe=""))
        url = f"/dicts/{quote(self._name, safe='')}{path}"

        if op.method == "GET":
            params = {
                field: json.dumps(query[field])
                for field in op.query_fields
                if query is not None and field in query
            }
            response = await self._http.request(
                "GET", url, params=params, headers=self._headers
            )
        elif op.method == "DELETE":
            response = await self._http.request("DELETE", url, headers=self._headers)
        else:
            response = await self._http.request(
                op.method,
                url,
                json=body if body is not None else {},
                headers=self._headers,
            )

        if response.status_code >= 400:
            try:
                envelope = ErrorEnvelope.model_validate(response.json())
            except Exception:
                raise BeaverRemoteError(
                    f"{response.status_code} {response.text}"
                ) from None
            raise_from_envelope(envelope)
        if not response.content:
            return None
        return response.json()

    async def set(self, key: str, value, ttl_seconds: float | None = None):
        return await self._send(
            "set",
            key=key,
            body={"value": value, "ttl_seconds": ttl_seconds},
        )

    async def get(self, key: str):
        return _model_value(self._model, await self._send("get", key=key))

    async def delete(self, key: str):
        return await self._send("delete", key=key)

    async def fetch(self, key: str, default: Any = None):
        value = await self._send("fetch", key=key, query={"default": default})
        return _typed_value(self._model, value, default)

    async def pop(self, key: str, default: Any = None):
        value = await self._send("pop", key=key, body={"default": default})
        return _typed_value(self._model, value, default)

    async def count(self) -> int:
        return await self._send("count")

    async def contains(self, key: str) -> bool:
        return await self._send("contains", key=key)

    async def clear(self):
        return await self._send("clear", body={})

    # --- local-only methods ---

    async def keys(self):
        raise LocalOnlyError(self._LOCAL_ONLY["keys"])
        yield  # noqa: makes this an async generator for `async for`

    async def values(self):
        raise LocalOnlyError(self._LOCAL_ONLY["values"])
        yield  # noqa

    async def items(self):
        raise LocalOnlyError(self._LOCAL_ONLY["items"])
        yield  # noqa

    async def dump(self, *args, **kwargs):
        raise LocalOnlyError(self._LOCAL_ONLY["dump"])

    async def load(self, *args, **kwargs):
        raise LocalOnlyError(self._LOCAL_ONLY["load"])

    def batched(self):
        raise LocalOnlyError(self._LOCAL_ONLY["batched"])


class AsyncBeaverClient:
    """Remote equivalent of :class:`beaver.AsyncBeaverDB` for this slice."""

    def __init__(self, base_url: str, api_key: str | None = None):
        headers = {"Authorization": f"Bearer {api_key}"} if api_key else {}
        self._http = httpx.AsyncClient(base_url=base_url, headers=headers, timeout=30.0)

    def dict(self, name: str, model=None, secret: str | None = None) -> RemoteDict:
        return RemoteDict(self._http, name, model, secret)

    async def close(self):
        await self._http.aclose()

    async def __aenter__(self):
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb):
        await self.close()


class BeaverClient:
    """Blocking facade over :class:`AsyncBeaverClient`.

    It reuses the local package's reactor and bridge, so a synchronous caller
    pays for one event-loop thread and never opens a local database.
    """

    def __init__(self, base_url: str, api_key: str | None = None):
        from .sync import _Reactor

        self._reactor = _Reactor()
        try:
            self._async = self._reactor.call(
                lambda: AsyncBeaverClient(base_url, api_key=api_key)
            )
        except BaseException:
            self._reactor.stop()
            raise
        self._closed = False

    def dict(self, name: str, model=None, secret: str | None = None):
        from .sync import BeaverBridge

        remote = self._reactor.call(
            lambda: self._async.dict(name, model=model, secret=secret)
        )
        return BeaverBridge(remote, self._reactor)

    def close(self):
        if self._closed:
            return
        try:
            self._reactor.call(self._async.close)
        finally:
            self._reactor.stop()
            self._closed = True

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc_val, exc_tb):
        self.close()


__all__ = ["AsyncBeaverClient", "BeaverClient", "RemoteDict"]
