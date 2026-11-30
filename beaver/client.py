"""AsyncBeaverClient + Remote* proxies — remote dispatch via httpx, hand-written wrappers."""

from __future__ import annotations

import asyncio
import json
import threading
from typing import Any, Callable, ClassVar, Sequence

import httpx

from .api import EndpointMeta
from .dicts import AsyncBeaverDict
from .lists import AsyncBeaverList
from .logs import AsyncBeaverLog
from .queues import AsyncBeaverQueue
from .sketches import AsyncBeaverSketch
from .errors import ErrorEnvelope, LocalOnlyError, raise_from_envelope
from .interfaces import LogEntry, QueueItem


def _model_value(model, value):
    """Rebuild a payload as the model the local manager would return."""
    if model is None or value is None:
        return value
    if isinstance(value, model):
        return value
    return model.model_validate(value)


def _queue_item(payload, model):
    if payload is None:
        return None
    return QueueItem(
        payload["priority"],
        payload["timestamp"],
        _model_value(model, payload["data"]),
    )


def _log_entry(payload, model):
    return LogEntry(payload["timestamp"], _model_value(model, payload["data"]))


def _build_remote_dispatchers(manager_cls, mount_prefix: str) -> dict[str, Callable]:
    """For each @expose'd method on manager_cls, build a remote dispatcher.

    Each dispatcher signature: (http: httpx.AsyncClient, name: str, **kwargs) -> Any
    """
    dispatchers: dict[str, Callable] = {}

    for method_name in dir(manager_cls):
        method = getattr(manager_cls, method_name, None)
        meta: EndpointMeta | None = getattr(method, "__beaver_endpoint__", None)
        if meta is None:
            continue

        async def _dispatch(
            http,
            name,
            _meta=meta,
            _prefix=mount_prefix,
            _factory=None,
            _headers=None,
            **kwargs,
        ):
            path = "/{name}" + _meta.path
            format_kwargs = {"name": name}
            for k in list(kwargs.keys()):
                placeholder = "{" + k + "}"
                if placeholder in path:
                    format_kwargs[k] = kwargs.pop(k)
            url = _prefix + path.format(**format_kwargs)
            factory = {k: json.dumps(v) for k, v in (_factory or {}).items()}

            if _meta.method == "GET":
                params = {k: json.dumps(v) for k, v in kwargs.items()}
                params.update(factory)
                response = await http.request(
                    "GET", url, params=params, headers=_headers
                )
            elif _meta.method == "DELETE":
                response = await http.request(
                    "DELETE", url, params=factory, headers=_headers
                )
            else:
                response = await http.request(
                    _meta.method, url, params=factory, json=kwargs, headers=_headers
                )

            if response.status_code >= 400:
                env = ErrorEnvelope.model_validate(response.json())
                raise_from_envelope(env)
            if response.content:
                return response.json()
            return None

        dispatchers[method_name] = _dispatch

    return dispatchers


class RemoteDict:
    """Remote proxy for AsyncBeaverDict.

    Hand-written wrappers around _BUILDERS keep the class IDE-introspectable.
    Local-only methods (keys/values/items/dump/load/batched) raise LocalOnlyError.
    """

    _BUILDERS: ClassVar[dict[str, Callable]] = _build_remote_dispatchers(
        AsyncBeaverDict, "/dicts"
    )

    def __init__(
        self, http: httpx.AsyncClient, name: str, model=None, secret: str | None = None
    ):
        self._http = http
        self._name = name
        self._model = model
        # A secret never travels in a URL; the server reads this header.
        self._headers = {"X-Beaver-Secret": secret} if secret else None

    async def _call(self, method: str, **kwargs):
        return await self._BUILDERS[method](
            self._http, self._name, _headers=self._headers, **kwargs
        )

    # --- @expose'd methods ---

    async def set(self, key: str, value, ttl_seconds: float | None = None):
        return await self._call("set", key=key, value=value, ttl_seconds=ttl_seconds)

    async def get(self, key: str):
        return await self._call("get", key=key)

    async def delete(self, key: str):
        return await self._call("delete", key=key)

    async def fetch(self, key: str, default=None):
        return await self._call("fetch", key=key, default=default)

    async def pop(self, key: str, default=None):
        return await self._call("pop", key=key, default=default)

    async def count(self) -> int:
        return await self._call("count")

    async def contains(self, key: str) -> bool:
        return await self._call("contains", key=key)

    async def clear(self):
        return await self._call("clear")

    # --- @local_only methods ---

    async def keys(self):
        raise LocalOnlyError(AsyncBeaverDict.keys.__beaver_local_only__)
        yield  # noqa: makes this an async generator so `async for` syntax works

    async def values(self):
        raise LocalOnlyError(AsyncBeaverDict.values.__beaver_local_only__)
        yield  # noqa

    async def items(self):
        raise LocalOnlyError(AsyncBeaverDict.items.__beaver_local_only__)
        yield  # noqa

    async def dump(self, *args, **kwargs):
        raise LocalOnlyError(AsyncBeaverDict.dump.__beaver_local_only__)

    async def load(self, *args, **kwargs):
        raise LocalOnlyError(AsyncBeaverDict.load.__beaver_local_only__)

    def batched(self):
        raise LocalOnlyError(AsyncBeaverDict.batched.__beaver_local_only__)


class RemoteList:
    """Remote proxy for AsyncBeaverList.

    Hand-written wrappers around _BUILDERS keep the class IDE-introspectable.
    Local-only methods (dump/load/batched) raise LocalOnlyError.
    """

    _BUILDERS: ClassVar[dict[str, Callable]] = _build_remote_dispatchers(
        AsyncBeaverList, "/lists"
    )

    def __init__(self, http: httpx.AsyncClient, name: str, model=None):
        self._http = http
        self._name = name
        self._model = model

    # --- @expose'd methods ---

    async def count(self) -> int:
        return await self._BUILDERS["count"](self._http, self._name)

    async def get(self, index: int):
        return await self._BUILDERS["get"](self._http, self._name, index=index)

    async def set(self, index: int, value):
        return await self._BUILDERS["set"](
            self._http, self._name, index=index, value=value
        )

    async def delete(self, index: int):
        return await self._BUILDERS["delete"](self._http, self._name, index=index)

    async def contains(self, value) -> bool:
        return await self._BUILDERS["contains"](self._http, self._name, value=value)

    async def push(self, value):
        return await self._BUILDERS["push"](self._http, self._name, value=value)

    async def prepend(self, value):
        return await self._BUILDERS["prepend"](self._http, self._name, value=value)

    async def insert(self, index: int, value):
        return await self._BUILDERS["insert"](
            self._http, self._name, index=index, value=value
        )

    async def pop(self):
        return await self._BUILDERS["pop"](self._http, self._name)

    async def deque(self):
        return await self._BUILDERS["deque"](self._http, self._name)

    async def clear(self):
        return await self._BUILDERS["clear"](self._http, self._name)

    # --- @local_only methods ---

    async def dump(self, *args, **kwargs):
        raise LocalOnlyError(AsyncBeaverList.dump.__beaver_local_only__)

    async def load(self, *args, **kwargs):
        raise LocalOnlyError(AsyncBeaverList.load.__beaver_local_only__)

    def batched(self):
        raise LocalOnlyError(AsyncBeaverList.batched.__beaver_local_only__)


class RemoteQueue:
    """Remote proxy for AsyncBeaverQueue.

    Local-only methods (dump/load) raise LocalOnlyError.
    """

    _BUILDERS: ClassVar[dict[str, Callable]] = _build_remote_dispatchers(
        AsyncBeaverQueue, "/queues"
    )

    def __init__(self, http: httpx.AsyncClient, name: str, model=None):
        self._http = http
        self._name = name
        self._model = model

    # --- @expose'd methods ---

    def _call(self, method: str, **kwargs):
        return self._BUILDERS[method](self._http, self._name, **kwargs)

    async def put(self, data, priority: float):
        return await self._call("put", data=data, priority=priority)

    async def peek(self):
        return _queue_item(await self._call("peek"), self._model)

    async def get(self, block: bool = True, timeout: float | None = None):
        return _queue_item(
            await self._call("get", block=block, timeout=timeout), self._model
        )

    async def count(self) -> int:
        return await self._BUILDERS["count"](self._http, self._name)

    async def clear(self):
        return await self._BUILDERS["clear"](self._http, self._name)

    # --- @local_only methods ---

    async def dump(self, *args, **kwargs):
        raise LocalOnlyError(AsyncBeaverQueue.dump.__beaver_local_only__)

    async def load(self, *args, **kwargs):
        raise LocalOnlyError(AsyncBeaverQueue.load.__beaver_local_only__)


class RemoteLog:
    """Remote proxy for AsyncBeaverLog.

    Local-only methods (live/dump/load/batched) raise LocalOnlyError.
    """

    _BUILDERS: ClassVar[dict[str, Callable]] = _build_remote_dispatchers(
        AsyncBeaverLog, "/logs"
    )

    def __init__(
        self,
        http: httpx.AsyncClient,
        name: str,
        model=None,
        indexed: Sequence[str] | None = None,
    ):
        self._http = http
        self._name = name
        self._model = model
        self._factory = {"indexed": list(indexed)} if indexed is not None else None

    def _call(self, method: str, **kwargs):
        return self._BUILDERS[method](
            self._http, self._name, _factory=self._factory, **kwargs
        )

    # --- @expose'd methods ---

    async def log(self, data, timestamp: float | None = None):
        return await self._call("log", data=data, timestamp=timestamp)

    async def range(
        self,
        start: float | None = None,
        end: float | None = None,
        limit: int | None = None,
        order: str = "ASC",
        offset: int | None = None,
    ):
        # `where` stays local: filters have no wire encoding yet (#44).
        entries = await self._call(
            "range",
            start=start,
            end=end,
            limit=limit,
            order=order,
            offset=offset,
        )
        return [_log_entry(entry, self._model) for entry in entries]

    async def count(self) -> int:
        return await self._call("count")

    async def clear(self):
        return await self._call("clear")

    # --- @local_only methods ---

    async def live(self, *args, **kwargs):
        raise LocalOnlyError(AsyncBeaverLog.live.__beaver_local_only__)
        yield  # noqa

    async def dump(self, *args, **kwargs):
        raise LocalOnlyError(AsyncBeaverLog.dump.__beaver_local_only__)

    async def load(self, *args, **kwargs):
        raise LocalOnlyError(AsyncBeaverLog.load.__beaver_local_only__)

    def batched(self):
        raise LocalOnlyError(AsyncBeaverLog.batched.__beaver_local_only__)


class RemoteSketch:
    """Remote proxy for AsyncBeaverSketch.

    The capacity and error rate travel as query parameters on every call, so
    the server opens the sketch with the shape the caller asked for instead of
    its defaults. A stored sketch with another shape is refused by name.
    """

    _BUILDERS: ClassVar[dict[str, Callable]] = _build_remote_dispatchers(
        AsyncBeaverSketch, "/sketches"
    )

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
        self._model = model
        self._factory = {"capacity": capacity, "error_rate": error_rate}

    async def add(self, item):
        return await self._BUILDERS["add"](
            self._http, self._name, _factory=self._factory, item=item
        )

    async def contains(self, item) -> bool:
        return await self._BUILDERS["contains"](
            self._http, self._name, _factory=self._factory, item=item
        )

    async def count(self) -> int:
        return await self._BUILDERS["count"](
            self._http, self._name, _factory=self._factory
        )

    async def clear(self):
        return await self._BUILDERS["clear"](
            self._http, self._name, _factory=self._factory
        )

    def batched(self):
        raise LocalOnlyError(AsyncBeaverSketch.batched.__beaver_local_only__)


class AsyncBeaverClient:
    """Remote-DB equivalent of AsyncBeaverDB. Use beaver.connect(url) instead of instantiating directly."""

    def __init__(self, base_url: str, api_key: str | None = None):
        headers = {"Authorization": f"Bearer {api_key}"} if api_key else {}
        self._http = httpx.AsyncClient(base_url=base_url, headers=headers, timeout=30.0)

    def dict(self, name: str, model=None, secret: str | None = None) -> RemoteDict:
        return RemoteDict(self._http, name, model, secret)

    def list(self, name: str, model=None) -> RemoteList:
        return RemoteList(self._http, name, model)

    def queue(self, name: str, model=None) -> RemoteQueue:
        return RemoteQueue(self._http, name, model)

    def log(
        self, name: str, model=None, indexed: Sequence[str] | None = None
    ) -> RemoteLog:
        return RemoteLog(self._http, name, model, indexed)

    def sketch(
        self,
        name: str,
        capacity: int = 1_000_000,
        error_rate: float = 0.01,
        model=None,
    ) -> RemoteSketch:
        return RemoteSketch(self._http, name, capacity, error_rate, model)

    async def close(self):
        await self._http.aclose()


class BeaverClient:
    """Sync portal over AsyncBeaverClient — mirrors BeaverDB's reactor-thread pattern."""

    def __init__(self, base_url: str, api_key: str | None = None):
        self._loop = asyncio.new_event_loop()
        self._thread = threading.Thread(
            target=self._loop.run_forever, daemon=True, name="BeaverClient-Reactor"
        )
        self._thread.start()

        async def init():
            return AsyncBeaverClient(base_url, api_key=api_key)

        future = asyncio.run_coroutine_threadsafe(init(), self._loop)
        self._async = future.result()
        self._closed = False

    def close(self):
        if self._closed:
            return

        async def shutdown():
            await self._async.close()

        future = asyncio.run_coroutine_threadsafe(shutdown(), self._loop)
        future.result()
        self._loop.call_soon_threadsafe(self._loop.stop)
        self._thread.join(timeout=1.0)
        self._closed = True

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc_val, exc_tb):
        self.close()

    def dict(self, name: str, model=None, secret: str | None = None):
        return self._bridged(lambda: self._async.dict(name, model, secret))

    def list(self, name: str, model=None):
        return self._bridged(lambda: self._async.list(name, model))

    def queue(self, name: str, model=None):
        return self._bridged(lambda: self._async.queue(name, model))

    def log(self, name: str, model=None, indexed: Sequence[str] | None = None):
        return self._bridged(lambda: self._async.log(name, model, indexed))

    def sketch(
        self,
        name: str,
        capacity: int = 1_000_000,
        error_rate: float = 0.01,
        model=None,
    ):
        return self._bridged(
            lambda: self._async.sketch(name, capacity, error_rate, model)
        )

    def _bridged(self, factory_sync):
        from .bridge import BeaverBridge

        async def factory():
            return factory_sync()

        future = asyncio.run_coroutine_threadsafe(factory(), self._loop)
        return BeaverBridge(future.result(), self._loop)
