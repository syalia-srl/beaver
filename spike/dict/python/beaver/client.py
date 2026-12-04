"""Async remote client for the released collection surface, plus a sync facade.

The client speaks the 2.5 wire shape over ``httpx`` and uses the same explicit
operation tables as the server. It never opens a local database and never falls
back to one; :mod:`beaver.errors` imports the native extension only to rebuild
typed exceptions. Local-only methods refuse with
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

from .api import (
    DICT_BY_NAME,
    DICT_LOCAL_ONLY,
    LIST_BY_NAME,
    LIST_LOCAL_ONLY,
    LOG_BY_NAME,
    LOG_LOCAL_ONLY,
    QUEUE_BY_NAME,
    QUEUE_LOCAL_ONLY,
    SKETCH_BY_NAME,
    SKETCH_LOCAL_ONLY,
    Operation,
)
from .errors import (
    BeaverRemoteError,
    ErrorEnvelope,
    LocalOnlyError,
    raise_from_envelope,
)
from .logs import FieldIndex, LogEntry
from .queues import QueueItem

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


async def _send(
    http: httpx.AsyncClient,
    prefix: str,
    operations: dict[str, Operation],
    operation: str,
    name: str,
    *,
    key: str | None = None,
    index: int | None = None,
    body: dict[str, Any] | None = None,
    query: dict[str, Any] | None = None,
    factory: dict[str, Any] | None = None,
    headers: dict[str, str] | None = None,
):
    op = operations[operation]
    path = op.path
    if "key" in op.path_fields:
        if key is None:
            raise ValueError(f"{prefix[1:]}.{operation}() requires a key")
        path = path.replace("{key}", quote(key, safe=""))
    if "index" in op.path_fields:
        if index is None:
            raise ValueError(f"{prefix[1:]}.{operation}() requires an index")
        path = path.replace("{index}", quote(str(index), safe=""))
    url = f"{prefix}/{quote(name, safe='')}{path}"

    # A manager's own shape (a sketch's capacity and error rate) travels as
    # JSON-encoded query parameters on every method, exactly as 2.5 did.
    params = {field: json.dumps(value) for field, value in (factory or {}).items()}
    if op.method == "GET":
        params.update(
            {
                field: json.dumps(query[field])
                for field in op.query_fields
                if query is not None and field in query
            }
        )
        response = await http.request("GET", url, params=params, headers=headers)
    elif op.method == "DELETE":
        response = await http.request("DELETE", url, params=params, headers=headers)
    else:
        response = await http.request(
            op.method,
            url,
            params=params,
            json=body if body is not None else {},
            headers=headers,
        )

    if response.status_code >= 400:
        try:
            envelope = ErrorEnvelope.model_validate(response.json())
        except Exception:
            raise BeaverRemoteError(f"{response.status_code} {response.text}") from None
        raise_from_envelope(envelope)
    if not response.content:
        return None
    return response.json()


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

    async def _request(self, operation: str, **kwargs):
        return await _send(
            self._http,
            "/dicts",
            DICT_BY_NAME,
            operation,
            self._name,
            headers=self._headers,
            **kwargs,
        )

    async def set(self, key: str, value, ttl_seconds: float | None = None):
        return await self._request(
            "set",
            key=key,
            body={"value": value, "ttl_seconds": ttl_seconds},
        )

    async def get(self, key: str):
        return _model_value(self._model, await self._request("get", key=key))

    async def delete(self, key: str):
        return await self._request("delete", key=key)

    async def fetch(self, key: str, default: Any = None):
        value = await self._request("fetch", key=key, query={"default": default})
        return _typed_value(self._model, value, default)

    async def pop(self, key: str, default: Any = None):
        value = await self._request("pop", key=key, body={"default": default})
        return _typed_value(self._model, value, default)

    async def count(self) -> int:
        return await self._request("count")

    async def contains(self, key: str) -> bool:
        return await self._request("contains", key=key)

    async def clear(self):
        return await self._request("clear", body={})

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


class RemoteList:
    """Remote proxy for :class:`beaver.AsyncBeaverList`.

    Only the eleven operations in :data:`beaver.api.LIST_OPERATIONS` exist over
    the wire. Dump/load and batched writes are local-only.
    """

    _LOCAL_ONLY: ClassVar[dict[str, str]] = LIST_LOCAL_ONLY

    def __init__(self, http: httpx.AsyncClient, name: str, model=None):
        self._http = http
        self._name = name
        self._model = model

    async def _request(self, operation: str, **kwargs):
        return await _send(
            self._http,
            "/lists",
            LIST_BY_NAME,
            operation,
            self._name,
            **kwargs,
        )

    async def clear(self):
        return await self._request("clear", body={})

    async def contains(self, value) -> bool:
        return await self._request("contains", query={"value": value})

    async def count(self) -> int:
        return await self._request("count")

    async def delete(self, index: int):
        return await self._request("delete", index=index)

    async def deque(self):
        return _model_value(self._model, await self._request("deque", body={}))

    async def get(self, index: int):
        return _model_value(self._model, await self._request("get", index=index))

    async def insert(self, index: int, value):
        return await self._request("insert", index=index, body={"value": value})

    async def pop(self):
        return _model_value(self._model, await self._request("pop", body={}))

    async def prepend(self, value):
        return await self._request("prepend", body={"value": value})

    async def push(self, value):
        return await self._request("push", body={"value": value})

    async def set(self, index: int, value):
        return await self._request("set", index=index, body={"value": value})

    # --- local-only methods ---

    async def dump(self, *args, **kwargs):
        raise LocalOnlyError(self._LOCAL_ONLY["dump"])

    async def load(self, *args, **kwargs):
        raise LocalOnlyError(self._LOCAL_ONLY["load"])

    def batched(self):
        raise LocalOnlyError(self._LOCAL_ONLY["batched"])


class RemoteQueue:
    """Remote proxy for :class:`beaver.AsyncBeaverQueue`.

    Only the five operations in :data:`beaver.api.QUEUE_OPERATIONS` exist over
    the wire. Dump/load are local-only.
    """

    _LOCAL_ONLY: ClassVar[dict[str, str]] = QUEUE_LOCAL_ONLY

    def __init__(self, http: httpx.AsyncClient, name: str, model=None):
        self._http = http
        self._name = name
        self._model = model

    async def _request(self, operation: str, **kwargs):
        return await _send(
            self._http,
            "/queues",
            QUEUE_BY_NAME,
            operation,
            self._name,
            **kwargs,
        )

    async def put(self, data, priority: float):
        return await self._request("put", body={"data": data, "priority": priority})

    async def peek(self):
        item = await self._request("peek")
        if item is None:
            return None
        return QueueItem(
            item["priority"],
            item["timestamp"],
            _model_value(self._model, item["data"]),
        )

    async def get(self, block: bool = True, timeout: float | None = None):
        item = await self._request("get", body={"block": block, "timeout": timeout})
        return QueueItem(
            item["priority"],
            item["timestamp"],
            _model_value(self._model, item["data"]),
        )

    async def count(self) -> int:
        return await self._request("count")

    async def clear(self):
        return await self._request("clear", body={})

    # --- local-only methods ---

    async def dump(self, *args, **kwargs):
        raise LocalOnlyError(self._LOCAL_ONLY["dump"])

    async def load(self, *args, **kwargs):
        raise LocalOnlyError(self._LOCAL_ONLY["load"])


class RemoteLog:
    """Remote proxy for :class:`beaver.AsyncBeaverLog`.

    Only the five operations in :data:`beaver.api.LOG_OPERATIONS` exist over
    the wire. Live, dump/load, batched, explain and reindex are local-only.
    """

    _LOCAL_ONLY: ClassVar[dict[str, str]] = LOG_LOCAL_ONLY

    def __init__(self, http: httpx.AsyncClient, name: str, model=None):
        self._http = http
        self._name = name
        self._model = model

    async def _request(self, operation: str, **kwargs):
        return await _send(
            self._http,
            "/logs",
            LOG_BY_NAME,
            operation,
            self._name,
            **kwargs,
        )

    async def log(self, data, timestamp: float | None = None):
        return await self._request("log", body={"data": data, "timestamp": timestamp})

    async def range(
        self,
        start: float | None = None,
        end: float | None = None,
        limit: int | None = None,
    ):
        rows = await self._request(
            "range", query={"start": start, "end": end, "limit": limit}
        )
        return [
            LogEntry(row["timestamp"], _model_value(self._model, row["data"]))
            for row in rows
        ]

    async def count(self) -> int:
        return await self._request("count")

    async def indexes(self):
        rows = await self._request("indexes")
        return [FieldIndex(**row) for row in rows]

    async def clear(self):
        return await self._request("clear", body={})

    # --- local-only methods ---

    async def live(self, *args, **kwargs):
        raise LocalOnlyError(self._LOCAL_ONLY["live"])
        yield  # noqa: makes this an async generator for `async for`

    async def dump(self, *args, **kwargs):
        raise LocalOnlyError(self._LOCAL_ONLY["dump"])

    async def load(self, *args, **kwargs):
        raise LocalOnlyError(self._LOCAL_ONLY["load"])

    def batched(self):
        raise LocalOnlyError(self._LOCAL_ONLY["batched"])

    def explain(self, *args, **kwargs):
        raise LocalOnlyError(self._LOCAL_ONLY["explain"])

    def reindex(self, *args, **kwargs):
        raise LocalOnlyError(self._LOCAL_ONLY["reindex"])


class RemoteSketch:
    """Remote proxy for :class:`beaver.AsyncBeaverSketch`.

    Only the four operations in :data:`beaver.api.SKETCH_OPERATIONS` exist over
    the wire. The capacity and error rate travel as query parameters on every
    call, as they did in 2.5, so the server opens the shape the caller asked
    for. Batched writes stay local.
    """

    _LOCAL_ONLY: ClassVar[dict[str, str]] = SKETCH_LOCAL_ONLY

    def __init__(
        self,
        http: httpx.AsyncClient,
        name: str,
        capacity: int = 1_000_000,
        error_rate: float = 0.01,
        model=None,
    ):
        self._http = http
        self._name = name
        # 2.5's RemoteSketch accepted a model but hashed the JSON value; the
        # 3.0 wire keeps the same shape and does not rebuild items as models.
        self._model = model
        self._factory = {"capacity": capacity, "error_rate": error_rate}

    async def _request(self, operation: str, **kwargs):
        return await _send(
            self._http,
            "/sketches",
            SKETCH_BY_NAME,
            operation,
            self._name,
            factory=self._factory,
            **kwargs,
        )

    async def add(self, item):
        return await self._request("add", body={"item": item})

    async def contains(self, item) -> bool:
        return await self._request("contains", query={"item": item})

    async def count(self) -> int:
        return await self._request("count")

    async def clear(self):
        return await self._request("clear", body={})

    # --- local-only methods ---

    def batched(self):
        raise LocalOnlyError(self._LOCAL_ONLY["batched"])


class AsyncBeaverClient:
    """Remote equivalent of :class:`beaver.AsyncBeaverDB` for this slice."""

    def __init__(self, base_url: str, api_key: str | None = None):
        headers = {"Authorization": f"Bearer {api_key}"} if api_key else {}
        self._http = httpx.AsyncClient(base_url=base_url, headers=headers, timeout=30.0)

    def dict(self, name: str, model=None, secret: str | None = None) -> RemoteDict:
        return RemoteDict(self._http, name, model, secret)

    def list(self, name: str, model=None) -> RemoteList:
        return RemoteList(self._http, name, model)

    def queue(self, name: str, model=None) -> RemoteQueue:
        return RemoteQueue(self._http, name, model)

    def log(self, name: str, model=None) -> RemoteLog:
        return RemoteLog(self._http, name, model)

    def sketch(
        self,
        name: str,
        capacity: int = 1_000_000,
        error_rate: float = 0.01,
        model=None,
    ) -> RemoteSketch:
        return RemoteSketch(
            self._http, name, capacity=capacity, error_rate=error_rate, model=model
        )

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

    def _bridge(self, factory):
        from .sync import BeaverBridge

        return BeaverBridge(self._reactor.call(factory), self._reactor)

    def dict(self, name: str, model=None, secret: str | None = None):
        return self._bridge(lambda: self._async.dict(name, model=model, secret=secret))

    def list(self, name: str, model=None):
        return self._bridge(lambda: self._async.list(name, model=model))

    def queue(self, name: str, model=None):
        return self._bridge(lambda: self._async.queue(name, model=model))

    def log(self, name: str, model=None):
        return self._bridge(lambda: self._async.log(name, model=model))

    def sketch(
        self,
        name: str,
        capacity: int = 1_000_000,
        error_rate: float = 0.01,
        model=None,
    ):
        return self._bridge(
            lambda: self._async.sketch(
                name, capacity=capacity, error_rate=error_rate, model=model
            )
        )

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


__all__ = [
    "AsyncBeaverClient",
    "BeaverClient",
    "RemoteDict",
    "RemoteList",
    "RemoteLog",
    "RemoteQueue",
    "RemoteSketch",
]
