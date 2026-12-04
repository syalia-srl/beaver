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
import uuid
from base64 import b64decode, b64encode
from typing import Any, ClassVar
from urllib.parse import quote

import httpx
from pydantic import BaseModel

from ._native import is_system_name
from .api import (
    BLOB_BY_NAME,
    BLOB_LOCAL_ONLY,
    CHANNEL_LOCAL_ONLY,
    DICT_BY_NAME,
    DICT_LOCAL_ONLY,
    DOCS_BY_NAME,
    DOCS_LOCAL_ONLY,
    EVENTS_LOCAL_ONLY,
    GRAPH_LOCAL_ONLY,
    LIST_BY_NAME,
    LIST_LOCAL_ONLY,
    LOG_BY_NAME,
    LOG_LOCAL_ONLY,
    LOCK_LOCAL_ONLY,
    QUEUE_BY_NAME,
    QUEUE_LOCAL_ONLY,
    SKETCH_BY_NAME,
    SKETCH_LOCAL_ONLY,
    VECTOR_BY_NAME,
    Operation,
)
from .blobs import BlobItem
from .errors import (
    BeaverRemoteError,
    ErrorEnvelope,
    LocalOnlyError,
    raise_from_envelope,
)
from .docs import Document, ScoredDocument
from .logs import FieldIndex, LogEntry
from .queries import Filter
from .queues import QueueItem
from .vectors import VectorHit, VectorItem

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


def _encode_bytes(value: bytes) -> str:
    if not isinstance(value, bytes):
        raise TypeError("Blob data must be bytes.")
    return b64encode(value).decode("ascii")


def _decode_bytes(value, field: str = "data") -> bytes:
    if not isinstance(value, str):
        raise ValueError(f"{field} must be a base64 string")
    try:
        return b64decode(value.encode("ascii"), validate=True)
    except Exception as error:
        raise ValueError(f"{field} is not valid base64") from error


def _document_model(model):
    return Document[model] if model is not None else Document[Any]


def _jsonable(value):
    """Turn a model or a nested container into the JSON the wire carries."""
    if isinstance(value, BaseModel):
        return value.model_dump(mode="json")
    if isinstance(value, dict):
        return {str(key): _jsonable(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_jsonable(item) for item in value]
    return value


def _filters_wire(filters):
    if not filters:
        return None
    return [
        {
            "path": item.path,
            "operator": item.operator,
            "value": _jsonable(item.value),
        }
        for item in filters
    ]


async def _send(
    http: httpx.AsyncClient,
    prefix: str,
    operations: dict[str, Operation],
    operation: str,
    name: str,
    *,
    key: str | None = None,
    index: int | None = None,
    item_id: str | None = None,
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
    if "id" in op.path_fields:
        if item_id is None:
            raise ValueError(f"{prefix[1:]}.{operation}() requires an id")
        path = path.replace("{id}", quote(item_id, safe=""))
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

    def is_system(self) -> bool:
        """The C14 local-introspection predicate, with no wire route."""
        return is_system_name(self._name)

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


class RemoteBlob:
    """Remote proxy for :class:`beaver.AsyncBeaverBlob`.

    Binary values travel as strict base64 inside JSON; a byte sequence therefore
    round-trips exactly, including NUL bytes and values above 0x7f. Iteration
    answers a snapshot list, which is the same snapshot the native manager
    reads. Dump/load and batched writes stay local.
    """

    _LOCAL_ONLY: ClassVar[dict[str, str]] = BLOB_LOCAL_ONLY

    def __init__(self, http: httpx.AsyncClient, name: str):
        self._http = http
        self._name = name

    async def _request(self, operation: str, **kwargs):
        return await _send(
            self._http, "/blobs", BLOB_BY_NAME, operation, self._name, **kwargs
        )

    async def put(self, key: str, data: bytes, metadata: dict | None = None):
        return await self._request(
            "put", key=key, body={"data": _encode_bytes(data), "metadata": metadata}
        )

    async def fetch(self, key: str) -> BlobItem:
        payload = await self._request("fetch", key=key)
        return BlobItem(
            payload["key"],
            _decode_bytes(payload["data"]),
            payload["metadata"],
        )

    async def get(self, key: str) -> bytes:
        payload = await self._request("get", key=key)
        return _decode_bytes(payload["data"])

    async def set(self, key: str, data: bytes):
        return await self._request("set", key=key, body={"data": _encode_bytes(data)})

    async def delete(self, key: str):
        return await self._request("delete", key=key)

    async def count(self) -> int:
        return await self._request("count")

    async def contains(self, key: str) -> bool:
        return await self._request("contains", key=key)

    async def clear(self):
        return await self._request("clear", body={})

    async def keys(self):
        for key in await self._request("keys"):
            yield key

    async def items(self):
        for row in await self._request("items"):
            yield row["key"], _decode_bytes(row["data"])

    # --- local-only methods ---

    async def dump(self, *args, **kwargs):
        raise LocalOnlyError(self._LOCAL_ONLY["dump"])

    async def load(self, *args, **kwargs):
        raise LocalOnlyError(self._LOCAL_ONLY["load"])

    def batched(self):
        raise LocalOnlyError(self._LOCAL_ONLY["batched"])


class RemoteDocumentQuery:
    """The remote form of :class:`beaver.DocumentQuery`.

    It accumulates the same clauses and executes them through the one
    ``docs.search`` route. Filters and sort order use the same JSON encoding as
    the native query, so a remote query is not a reduced dialect.
    """

    # The sync bridge must return this builder unexecuted; see beaver.sync.
    _beaver_builder = True

    def __init__(self, documents: "RemoteDocuments"):
        self._documents = documents
        self._search_query: str | None = None
        self._search_fields: list[str] | None = None
        self._fuzzy_query: str | None = None
        self._filters: list[Filter] = []
        self._sort_fields: list[tuple[str, str]] = []
        self._limit: int | None = None
        self._offset: int | None = None

    def fts(self, query: str, on: list[str] | None = None) -> "RemoteDocumentQuery":
        self._search_query = query
        self._search_fields = on
        return self

    def fuzzy(self, query: str) -> "RemoteDocumentQuery":
        self._fuzzy_query = query
        return self

    def where(self, *expressions) -> "RemoteDocumentQuery":
        for expression in expressions:
            if not isinstance(expression, Filter):
                raise TypeError(
                    f"Expression {expression} is invalid. "
                    "Use `query(Model)` to create valid filters."
                )
        self._filters.extend(expressions)
        return self

    def sort(self, **kwargs: str) -> "RemoteDocumentQuery":
        self._sort_fields.extend(kwargs.items())
        return self

    def limit(self, limit: int) -> "RemoteDocumentQuery":
        self._limit = limit
        return self

    def offset(self, offset: int) -> "RemoteDocumentQuery":
        self._offset = offset
        return self

    async def execute(self) -> list[ScoredDocument]:
        return await self._documents._search(
            self._search_query,
            self._search_fields,
            self._fuzzy_query is not None,
            self._fuzzy_query,
            self._filters,
            self._sort_fields,
            self._limit,
            self._offset,
        )

    def __await__(self):
        return self.execute().__await__()

    async def __aiter__(self):
        for document in await self.execute():
            yield document


class RemoteDocuments:
    """Remote proxy for :class:`beaver.AsyncBeaverDocuments`.

    Only the seven operations in :data:`beaver.api.DOCS_OPERATIONS` exist over
    the wire; ``query()`` returns a remote builder over the shared ``search``
    route. Dump/load and batched writes stay local.
    """

    _LOCAL_ONLY: ClassVar[dict[str, str]] = DOCS_LOCAL_ONLY

    def __init__(self, http: httpx.AsyncClient, name: str, model=None):
        self._http = http
        self._name = name
        self._model = model
        self._doc_model = _document_model(model)

    async def _request(self, operation: str, **kwargs):
        return await _send(
            self._http, "/docs", DOCS_BY_NAME, operation, self._name, **kwargs
        )

    def _document(self, payload) -> Document:
        return self._doc_model(id=payload["id"], body=payload["body"])

    def _scored(self, payload) -> ScoredDocument:
        document = self._document(payload["document"])
        if self._model is None:
            return ScoredDocument(document=document, score=payload["score"])
        return ScoredDocument[self._model](document=document, score=payload["score"])

    async def index(
        self,
        document: Document | None = None,
        id: str | None = None,
        body=None,
        fts: bool = True,
        fuzzy: bool = False,
    ) -> Document:
        wire: dict[str, Any] = {"fts": fts, "fuzzy": fuzzy}
        if document is not None:
            if isinstance(document, Document):
                wire["document"] = {
                    "id": document.id,
                    "body": _jsonable(document.body),
                }
            else:
                wire["id"] = id or uuid.uuid4().hex
                wire["body"] = _jsonable(document)
        else:
            wire["id"] = id
            wire["body"] = _jsonable(body)
        return self._document(await self._request("index", body=wire))

    async def get(self, id: str) -> Document:
        return self._document(await self._request("get", item_id=id))

    async def get_many(self, ids: list[str]) -> list[Document]:
        rows = await self._request("get_many", body={"ids": list(ids)})
        return [self._document(row) for row in rows]

    async def drop(self, id_or_document: str | Document):
        item_id = (
            id_or_document.id
            if isinstance(id_or_document, Document)
            else id_or_document
        )
        return await self._request("drop", item_id=item_id)

    def query(self) -> RemoteDocumentQuery:
        return RemoteDocumentQuery(self)

    async def _search(
        self,
        query: str | None,
        on: list[str] | None,
        fuzzy: bool,
        fuzzy_query: str | None,
        filters: list[Filter],
        sort_fields: list[tuple[str, str]],
        limit: int | None,
        offset: int | None,
    ) -> list[ScoredDocument]:
        rows = await self._request(
            "search",
            body={
                "query": query,
                "on": on,
                "fuzzy": fuzzy,
                "fuzzy_query": fuzzy_query,
                "filters": _filters_wire(filters),
                "sort": [list(pair) for pair in sort_fields] if sort_fields else None,
                "limit": limit,
                "offset": offset,
            },
        )
        return [self._scored(row) for row in rows]

    async def search(
        self,
        query: str | None = None,
        on: list[str] | None = None,
        fuzzy: bool = False,
        *,
        where: list | None = None,
        sort: dict | None = None,
        limit: int | None = None,
        offset: int | None = None,
    ) -> list[ScoredDocument]:
        builder = self.query()
        if query is not None:
            builder = builder.fuzzy(query) if fuzzy else builder.fts(query, on=on)
        if where:
            builder = builder.where(*where)
        if sort:
            builder = builder.sort(**sort)
        if limit is not None:
            builder = builder.limit(limit)
        if offset is not None:
            builder = builder.offset(offset)
        return await builder.execute()

    async def count(self) -> int:
        return await self._request("count")

    async def clear(self):
        return await self._request("clear", body={})

    # --- local-only methods ---

    async def dump(self, *args, **kwargs):
        raise LocalOnlyError(self._LOCAL_ONLY["dump"])

    async def load(self, *args, **kwargs):
        raise LocalOnlyError(self._LOCAL_ONLY["load"])

    def batched(self):
        raise LocalOnlyError(self._LOCAL_ONLY["batched"])


class RemoteVectors:
    """Remote proxy for :class:`beaver.AsyncBeaverVectors`.

    The collection's ``dim``, ``metric`` and ``exact_bytes`` travel as
    JSON-encoded query parameters on every call, so the server opens the shape
    the caller asked for. ``near`` answers the native distance, compatibility
    score and the search statistics, not a reduced tuple.
    """

    def __init__(
        self,
        http: httpx.AsyncClient,
        name: str,
        model=None,
        *,
        dim: int | None = None,
        metric: str | None = None,
        exact_bytes: int | None = None,
    ):
        self._http = http
        self._name = name
        self._model = model
        self._factory = {
            key: value
            for key, value in (
                ("dim", dim),
                ("metric", metric),
                ("exact_bytes", exact_bytes),
            )
            if value is not None
        }

    async def _request(self, operation: str, **kwargs):
        return await _send(
            self._http,
            "/vectors",
            VECTOR_BY_NAME,
            operation,
            self._name,
            factory=self._factory,
            **kwargs,
        )

    def _metadata(self, value):
        if value is None or self._model is None:
            return value
        if isinstance(value, self._model):
            return value
        return self._model.model_validate(value)

    async def set(self, id: str, vector, metadata=None):
        return await self._request(
            "set",
            item_id=id,
            body={"vector": list(vector), "metadata": _jsonable(metadata)},
        )

    async def get(self, id: str) -> VectorItem:
        payload = await self._request("get", item_id=id)
        return VectorItem(
            id=payload["id"],
            vector=payload["vector"],
            metadata=self._metadata(payload["metadata"]),
            score=payload["score"],
        )

    async def delete(self, id: str):
        return await self._request("delete", item_id=id)

    async def count(self) -> int:
        return await self._request("count")

    async def clear(self):
        return await self._request("clear", body={})

    async def near(
        self,
        query,
        k: int = 10,
        candidate_ids=None,
        filters=None,
        *,
        recall: float | None = None,
        exact: bool = False,
    ):
        payload = await self._request(
            "near",
            body={
                "query": list(query),
                "k": k,
                "candidate_ids": (
                    list(candidate_ids) if candidate_ids is not None else None
                ),
                "filters": _filters_wire(filters),
                "recall": recall,
                "exact": exact,
            },
        )
        hits = [
            VectorHit(
                hit["id"],
                hit["distance"],
                self._metadata(hit["metadata"]),
                hit["vector"],
                hit["score"],
            )
            for hit in payload["hits"]
        ]
        return hits, payload["stats"]


class RemoteGraph:
    """C2 refusal proxy for :class:`beaver.AsyncBeaverGraph`.

    Graph storage is ported, but graph coordination is process-local: decision
    C2 keeps all nine operations off the wire. Every method names itself in a
    typed refusal and none carries an HTTP client or a local engine.
    """

    _LOCAL_ONLY: ClassVar[dict[str, str]] = GRAPH_LOCAL_ONLY

    def __init__(self, name: str, model=None):
        self._name = name
        self._model = model

    async def link(self, source: str, target: str, label: str, metadata=None) -> None:
        raise LocalOnlyError(self._LOCAL_ONLY["link"])

    async def unlink(self, source: str, target: str, label: str) -> None:
        raise LocalOnlyError(self._LOCAL_ONLY["unlink"])

    async def linked(self, source: str, target: str, label: str) -> bool:
        raise LocalOnlyError(self._LOCAL_ONLY["linked"])

    async def get(self, source: str, target: str, label: str):
        raise LocalOnlyError(self._LOCAL_ONLY["get"])

    async def children(self, source: str, label: str | None = None):
        raise LocalOnlyError(self._LOCAL_ONLY["children"])
        yield  # noqa: makes this an async generator for `async for`

    async def parents(self, target: str, label: str | None = None):
        raise LocalOnlyError(self._LOCAL_ONLY["parents"])
        yield  # noqa

    async def edges(self, source: str, label: str | None = None):
        raise LocalOnlyError(self._LOCAL_ONLY["edges"])
        yield  # noqa

    async def count(self) -> int:
        raise LocalOnlyError(self._LOCAL_ONLY["count"])

    async def clear(self) -> None:
        raise LocalOnlyError(self._LOCAL_ONLY["clear"])


class RemoteChannel:
    """C2 refusal proxy for :class:`beaver.AsyncBeaverChannel`."""

    _LOCAL_ONLY: ClassVar[dict[str, str]] = CHANNEL_LOCAL_ONLY

    def __init__(self, name: str, model=None):
        self._name = name
        self._model = model

    async def publish(self, payload) -> None:
        raise LocalOnlyError(self._LOCAL_ONLY["publish"])

    async def history(self, limit: int = 100):
        raise LocalOnlyError(self._LOCAL_ONLY["history"])

    async def count(self) -> int:
        raise LocalOnlyError(self._LOCAL_ONLY["count"])

    async def clear(self) -> None:
        raise LocalOnlyError(self._LOCAL_ONLY["clear"])

    async def listen(self):
        raise LocalOnlyError(self._LOCAL_ONLY["listen"])
        yield  # noqa: makes this an async generator for `async for`


class RemoteLock:
    """C2 refusal proxy for :class:`beaver.AsyncBeaverLock`."""

    _LOCAL_ONLY: ClassVar[dict[str, str]] = LOCK_LOCAL_ONLY

    def __init__(
        self,
        name: str,
        timeout: float | None = None,
        lock_ttl: float = 60.0,
        poll_interval: float = 0.1,
    ):
        self._name = name
        self._timeout = timeout
        self._lock_ttl = lock_ttl
        self._poll_interval = poll_interval

    async def acquire(
        self,
        timeout: float | None = None,
        lock_ttl: float | None = None,
        poll_interval: float | None = None,
        block: bool = True,
    ) -> bool:
        raise LocalOnlyError(self._LOCAL_ONLY["acquire"])

    async def release(self) -> None:
        raise LocalOnlyError(self._LOCAL_ONLY["release"])

    async def renew(self, lock_ttl: float | None = None) -> bool:
        raise LocalOnlyError(self._LOCAL_ONLY["renew"])

    async def clear(self) -> bool:
        raise LocalOnlyError(self._LOCAL_ONLY["clear"])


class RemoteEvents:
    """C2 refusal proxy for :class:`beaver.AsyncBeaverEvents`."""

    _LOCAL_ONLY: ClassVar[dict[str, str]] = EVENTS_LOCAL_ONLY

    def __init__(self, name: str, model=None):
        self._name = name
        self._model = model

    async def attach(self, event: str, callback):
        raise LocalOnlyError(self._LOCAL_ONLY["attach"])

    async def detach(self, event: str, callback) -> None:
        raise LocalOnlyError(self._LOCAL_ONLY["detach"])

    async def emit(self, event: str, payload) -> None:
        raise LocalOnlyError(self._LOCAL_ONLY["emit"])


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

    def blob(self, name: str) -> RemoteBlob:
        return RemoteBlob(self._http, name)

    def docs(self, name: str, model=None) -> RemoteDocuments:
        return RemoteDocuments(self._http, name, model)

    def vectors(
        self,
        name: str,
        model=None,
        *,
        dim: int | None = None,
        metric: str | None = None,
        exact_bytes: int | None = None,
    ) -> RemoteVectors:
        return RemoteVectors(
            self._http,
            name,
            model,
            dim=dim,
            metric=metric,
            exact_bytes=exact_bytes,
        )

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

    # --- decision C2: public factories, typed local-only refusals ---

    def graph(self, name: str, model=None) -> RemoteGraph:
        return RemoteGraph(name, model=model)

    def channel(self, name: str, model=None) -> RemoteChannel:
        return RemoteChannel(name, model=model)

    def events(self, name: str, model=None) -> RemoteEvents:
        return RemoteEvents(name, model=model)

    def lock(
        self,
        name: str,
        timeout: float | None = None,
        lock_ttl: float = 60.0,
        poll_interval: float = 0.1,
    ) -> RemoteLock:
        return RemoteLock(
            name, timeout=timeout, lock_ttl=lock_ttl, poll_interval=poll_interval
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

    def blob(self, name: str):
        return self._bridge(lambda: self._async.blob(name))

    def docs(self, name: str, model=None):
        return self._bridge(lambda: self._async.docs(name, model=model))

    def vectors(
        self,
        name: str,
        model=None,
        *,
        dim: int | None = None,
        metric: str | None = None,
        exact_bytes: int | None = None,
    ):
        return self._bridge(
            lambda: self._async.vectors(
                name,
                model=model,
                dim=dim,
                metric=metric,
                exact_bytes=exact_bytes,
            )
        )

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

    # --- decision C2: public factories, typed local-only refusals ---

    def graph(self, name: str, model=None):
        return self._bridge(lambda: self._async.graph(name, model=model))

    def channel(self, name: str, model=None):
        return self._bridge(lambda: self._async.channel(name, model=model))

    def events(self, name: str, model=None):
        return self._bridge(lambda: self._async.events(name, model=model))

    def lock(
        self,
        name: str,
        timeout: float | None = None,
        lock_ttl: float = 60.0,
        poll_interval: float = 0.1,
    ):
        return self._bridge(
            lambda: self._async.lock(
                name,
                timeout=timeout,
                lock_ttl=lock_ttl,
                poll_interval=poll_interval,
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
    "RemoteBlob",
    "RemoteChannel",
    "RemoteDict",
    "RemoteDocuments",
    "RemoteDocumentQuery",
    "RemoteEvents",
    "RemoteGraph",
    "RemoteList",
    "RemoteLog",
    "RemoteLock",
    "RemoteQueue",
    "RemoteSketch",
    "RemoteVectors",
]
