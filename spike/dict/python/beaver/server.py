"""FastAPI app factory for the released remote collection surface.

The server is a thin adapter over the native engine. It mounts only the
explicit operations in :mod:`beaver.api`; there is no introspection, no
``getattr`` dispatch, no raw SQL endpoint and no internal-manager endpoint.

``create_app`` needs an already connected :class:`beaver.AsyncBeaverDB`:

    db = await AsyncBeaverDB("app.db").connect()
    app = create_app(db, api_key="...")

Install the optional ``remote`` extra for FastAPI and httpx.
"""

from __future__ import annotations

import json
from base64 import b64decode, b64encode
from typing import TYPE_CHECKING, Any, Callable

from fastapi import APIRouter, FastAPI, Request
from fastapi.responses import JSONResponse
from starlette.middleware.base import BaseHTTPMiddleware

from . import __version__
from .api import (
    BLOB_OPERATIONS,
    DICT_OPERATIONS,
    DOCS_OPERATIONS,
    LIST_OPERATIONS,
    LOG_OPERATIONS,
    QUEUE_OPERATIONS,
    SKETCH_OPERATIONS,
    VECTOR_OPERATIONS,
    Operation,
)
from .docs import Document
from .queries import Filter
from .errors import (
    ErrorEnvelope,
    envelope_from_exception,
    http_code_for,
)

if TYPE_CHECKING:
    from . import AsyncBeaverDB


class BearerAuthMiddleware(BaseHTTPMiddleware):
    """Require the exact bearer token the app was built with."""

    def __init__(self, app, *, expected: str):
        super().__init__(app)
        self._expected = expected

    async def dispatch(self, request: Request, call_next):
        if request.headers.get("Authorization", "") != f"Bearer {self._expected}":
            envelope = ErrorEnvelope(
                error="AuthError", message="invalid or missing bearer token"
            )
            return JSONResponse(status_code=401, content=envelope.model_dump())
        return await call_next(request)


def _error_response(exc: Exception) -> JSONResponse:
    envelope = envelope_from_exception(exc)
    return JSONResponse(status_code=http_code_for(exc), content=envelope.model_dump())


async def _to_error_envelope(request: Request, exc: Exception) -> JSONResponse:
    return _error_response(exc)


def _path_arguments(op: Operation, params: dict[str, Any]) -> dict[str, Any]:
    arguments = {field: params[field] for field in op.path_fields}
    for field in op.int_fields:
        arguments[field] = int(arguments[field])
    return arguments


def _query_arguments(op: Operation, params: Any) -> dict[str, Any]:
    arguments: dict[str, Any] = {}
    for field in op.query_fields:
        if field in params:
            try:
                arguments[field] = json.loads(params[field])
            except json.JSONDecodeError as error:
                raise ValueError(f"query field {field!r} is not JSON") from error
    return arguments


async def _body_arguments(op: Operation, request: Request) -> dict[str, Any]:
    raw = await request.body()
    if not raw:
        body: dict[str, Any] = {}
    else:
        body = json.loads(raw)
        if not isinstance(body, dict):
            raise ValueError("request body must be a JSON object")
    return {field: body[field] for field in op.body_fields if field in body}


def _jsonify_result(result):
    """Return the released JSON shape: named tuples become objects.

    Nested containers are walked so a hit inside a result list keeps its field
    names instead of becoming a positional JSON array.
    """
    if result is None:
        return None
    if isinstance(result, tuple) and hasattr(result, "_asdict"):
        return {key: _jsonify_result(value) for key, value in result._asdict().items()}
    if isinstance(result, dict):
        return {key: _jsonify_result(value) for key, value in result.items()}
    if isinstance(result, (list, tuple)):
        return [_jsonify_result(value) for value in result]
    return result


def _encode_bytes(value: bytes) -> str:
    """Carry arbitrary bytes as strict base64 inside a JSON document."""
    return b64encode(value).decode("ascii")


def _decode_bytes(value: Any, field: str) -> bytes:
    """Decode one wire field, refusing anything that is not strict base64."""
    if not isinstance(value, str):
        raise ValueError(f"{field} must be a base64 string")
    try:
        return b64decode(value.encode("ascii"), validate=True)
    except Exception as error:
        raise ValueError(f"{field} is not valid base64") from error


def _filters_from_wire(value: Any) -> list[Filter] | None:
    """Rebuild native filters from the ``Filter`` JSON shape, never SQL text."""
    if value is None:
        return None
    if not isinstance(value, list):
        raise ValueError("filters must be a list")
    filters = []
    for item in value:
        if not isinstance(item, dict):
            raise ValueError("each filter must be an object")
        try:
            filters.append(
                Filter(
                    path=item["path"], operator=item["operator"], value=item["value"]
                )
            )
        except (KeyError, TypeError) as error:
            raise ValueError("each filter needs path, operator and value") from error
    return filters


async def _invoke_dict(manager, op: Operation, arguments: dict[str, Any]):
    """Call one registry operation explicitly, never by attribute name."""
    if op.name == "set":
        if "value" not in arguments:
            raise ValueError("set requires a value field")
        return await manager.set(
            arguments["key"],
            arguments["value"],
            arguments.get("ttl_seconds"),
        )
    if op.name == "get":
        return await manager.get(arguments["key"])
    if op.name == "delete":
        return await manager.delete(arguments["key"])
    if op.name == "fetch":
        return await manager.fetch(arguments["key"], arguments.get("default"))
    if op.name == "pop":
        return await manager.pop(arguments["key"], arguments.get("default"))
    if op.name == "count":
        return await manager.count()
    if op.name == "contains":
        return await manager.contains(arguments["key"])
    if op.name == "clear":
        return await manager.clear()
    raise AssertionError(f"unregistered dictionary operation: {op.name}")


async def _invoke_list(manager, op: Operation, arguments: dict[str, Any]):
    """Call one released list operation explicitly."""
    if op.name == "clear":
        return await manager.clear()
    if op.name == "contains":
        if "value" not in arguments:
            raise ValueError("list.contains() requires a value field")
        return await manager.contains(arguments["value"])
    if op.name == "count":
        return await manager.count()
    if op.name == "delete":
        return await manager.delete(arguments["index"])
    if op.name == "deque":
        return await manager.deque()
    if op.name == "get":
        return await manager.get(arguments["index"])
    if op.name == "insert":
        if "value" not in arguments:
            raise ValueError("list.insert() requires a value field")
        return await manager.insert(arguments["index"], arguments["value"])
    if op.name == "pop":
        return await manager.pop()
    if op.name == "prepend":
        if "value" not in arguments:
            raise ValueError("list.prepend() requires a value field")
        return await manager.prepend(arguments["value"])
    if op.name == "push":
        if "value" not in arguments:
            raise ValueError("list.push() requires a value field")
        return await manager.push(arguments["value"])
    if op.name == "set":
        if "value" not in arguments:
            raise ValueError("list.set() requires a value field")
        return await manager.set(arguments["index"], arguments["value"])
    raise AssertionError(f"unregistered list operation: {op.name}")


async def _invoke_queue(manager, op: Operation, arguments: dict[str, Any]):
    """Call one released queue operation explicitly."""
    if op.name == "clear":
        return await manager.clear()
    if op.name == "count":
        return await manager.count()
    if op.name == "get":
        return await manager.get(arguments.get("block", True), arguments.get("timeout"))
    if op.name == "peek":
        return await manager.peek()
    if op.name == "put":
        if "data" not in arguments:
            raise ValueError("queue.put() requires a data field")
        if "priority" not in arguments:
            raise ValueError("queue.put() requires a priority field")
        return await manager.put(arguments["data"], arguments["priority"])
    raise AssertionError(f"unregistered queue operation: {op.name}")


async def _invoke_sketch(manager, op: Operation, arguments: dict[str, Any]):
    """Call one released sketch operation explicitly."""
    if op.name == "add":
        if "item" not in arguments:
            raise ValueError("sketch.add() requires an item field")
        return await manager.add(arguments["item"])
    if op.name == "contains":
        if "item" not in arguments:
            raise ValueError("sketch.contains() requires an item field")
        return await manager.contains(arguments["item"])
    if op.name == "count":
        return await manager.count()
    if op.name == "clear":
        return await manager.clear()
    raise AssertionError(f"unregistered sketch operation: {op.name}")


async def _invoke_blob(manager, op: Operation, arguments: dict[str, Any]):
    """Call one C14 blob operation explicitly over the native manager."""
    if op.name == "put":
        if "data" not in arguments:
            raise ValueError("blob.put() requires a data field")
        return await manager.put(
            arguments["key"],
            _decode_bytes(arguments["data"], "data"),
            arguments.get("metadata"),
        )
    if op.name == "set":
        if "data" not in arguments:
            raise ValueError("blob.set() requires a data field")
        return await manager.set(
            arguments["key"], _decode_bytes(arguments["data"], "data")
        )
    if op.name == "fetch":
        item = await manager.fetch(arguments["key"])
        return {
            "key": item.key,
            "data": _encode_bytes(item.data),
            "metadata": item.metadata,
        }
    if op.name == "get":
        return {"data": _encode_bytes(await manager.get(arguments["key"]))}
    if op.name == "delete":
        return await manager.delete(arguments["key"])
    if op.name == "count":
        return await manager.count()
    if op.name == "contains":
        return await manager.contains(arguments["key"])
    if op.name == "clear":
        return await manager.clear()
    if op.name == "keys":
        return [key async for key in manager.keys()]
    if op.name == "items":
        return [
            {"key": key, "data": _encode_bytes(data)}
            async for key, data in manager.items()
        ]
    raise AssertionError(f"unregistered blob operation: {op.name}")


async def _invoke_docs(manager, op: Operation, arguments: dict[str, Any]):
    """Call one C14 document operation explicitly over the native manager."""
    if op.name == "index":
        document = arguments.get("document")
        if document is not None:
            if not isinstance(document, dict) or set(document) != {"id", "body"}:
                raise ValueError("document needs exactly an id and a body")
            document = Document(id=document["id"], body=document["body"])
        return await manager.index(
            document=document,
            id=arguments.get("id"),
            body=arguments.get("body"),
            fts=arguments.get("fts", True),
            fuzzy=arguments.get("fuzzy", False),
        )
    if op.name == "get":
        return await manager.get(arguments["id"])
    if op.name == "get_many":
        if "ids" not in arguments:
            raise ValueError("docs.get_many() requires an ids field")
        return await manager.get_many(arguments["ids"])
    if op.name == "drop":
        return await manager.drop(arguments["id"])
    if op.name == "search":
        sort = arguments.get("sort")
        if sort is not None:
            if not isinstance(sort, list):
                raise ValueError("sort must be a list of field/order pairs")
            try:
                sort = {field: order for field, order in sort}
            except (TypeError, ValueError) as error:
                raise ValueError("sort must be a list of field/order pairs") from error
        builder = manager.query()
        query = arguments.get("query")
        fuzzy_query = arguments.get("fuzzy_query")
        if query is not None:
            builder = builder.fts(query, on=arguments.get("on"))
        if fuzzy_query is not None:
            builder = builder.fuzzy(fuzzy_query)
        elif arguments.get("fuzzy", False) and query is not None:
            builder = builder.fuzzy(query)
        filters = _filters_from_wire(arguments.get("filters"))
        if filters:
            builder = builder.where(*filters)
        if sort:
            builder = builder.sort(**sort)
        if arguments.get("limit") is not None:
            builder = builder.limit(arguments["limit"])
        if arguments.get("offset") is not None:
            builder = builder.offset(arguments["offset"])
        return await builder.execute()
    if op.name == "count":
        return await manager.count()
    if op.name == "clear":
        return await manager.clear()
    raise AssertionError(f"unregistered document operation: {op.name}")


async def _invoke_vector(manager, op: Operation, arguments: dict[str, Any]):
    """Call one C14 vector operation explicitly over the native manager."""
    if op.name == "set":
        if "vector" not in arguments:
            raise ValueError("vectors.set() requires a vector field")
        return await manager.set(
            arguments["id"],
            arguments["vector"],
            arguments.get("metadata"),
        )
    if op.name == "get":
        return await manager.get(arguments["id"])
    if op.name == "delete":
        return await manager.delete(arguments["id"])
    if op.name == "count":
        return await manager.count()
    if op.name == "clear":
        return await manager.clear()
    if op.name == "near":
        if "query" not in arguments:
            raise ValueError("vectors.near() requires a query field")
        hits, stats = await manager.near(
            arguments["query"],
            arguments.get("k", 10),
            arguments.get("candidate_ids"),
            _filters_from_wire(arguments.get("filters")),
            recall=arguments.get("recall"),
            exact=arguments.get("exact", False),
        )
        return {"hits": hits, "stats": stats}
    raise AssertionError(f"unregistered vector operation: {op.name}")


async def _invoke_log(manager, op: Operation, arguments: dict[str, Any]):
    """Call one released log operation explicitly."""
    if op.name == "clear":
        return await manager.clear()
    if op.name == "count":
        return await manager.count()
    if op.name == "indexes":
        return await manager.indexes()
    if op.name == "log":
        if "data" not in arguments:
            raise ValueError("log.log() requires a data field")
        return await manager.log(arguments["data"], arguments.get("timestamp"))
    if op.name == "range":
        return await manager.range(
            arguments.get("start"),
            arguments.get("end"),
            arguments.get("limit"),
        )
    raise AssertionError(f"unregistered log operation: {op.name}")


def _collection_handler(
    op: Operation,
    manager_getter: Callable[[Any, str, Request], Any],
    invoke: Callable,
):
    async def handler(request: Request):
        try:
            db = request.app.state.beaver_db
            name = request.path_params["name"]
            manager = manager_getter(db, name, request)
            arguments = _path_arguments(op, request.path_params)
            arguments.update(_query_arguments(op, request.query_params))
            if op.method in ("POST", "PUT"):
                arguments.update(await _body_arguments(op, request))
            return _jsonify_result(await invoke(manager, op, arguments))
        except Exception as exc:
            # Catch here rather than in ServerErrorMiddleware: Starlette sends
            # the handler's response and then re-raises, which makes a client
            # see a closed connection instead of the typed envelope.
            return _error_response(exc)

    return handler


def _dict_manager(db, name: str, request: Request):
    # A secret never travels in a URL; the client sends this header.
    return db.dict(name, secret=request.headers.get("x-beaver-secret"))


def _list_manager(db, name: str, request: Request):
    return db.list(name)


def _queue_manager(db, name: str, request: Request):
    return db.queue(name)


def _log_manager(db, name: str, request: Request):
    return db.log(name)


def _blob_manager(db, name: str, request: Request):
    return db.blob(name)


def _docs_manager(db, name: str, request: Request):
    return db.docs(name)


def _vector_manager(db, name: str, request: Request):
    # The collection's shape travels as JSON-encoded query parameters on every
    # call, so the server opens the same dimension, metric and exact budget the
    # caller asked for; the native engine refuses a stored mismatch.
    factory: dict[str, Any] = {}
    for field in ("dim", "metric", "exact_bytes"):
        if field in request.query_params:
            try:
                factory[field] = json.loads(request.query_params[field])
            except json.JSONDecodeError as error:
                raise ValueError(f"query field {field!r} is not JSON") from error
    return db.vectors(name, **factory)


def _sketch_manager(db, name: str, request: Request):
    # The released client sends the sketch shape as query parameters on every
    # call, so the server opens the same options the caller asked for and the
    # native engine refuses a stored sketch with a different shape.
    factory: dict[str, Any] = {}
    for field in ("capacity", "error_rate"):
        if field in request.query_params:
            try:
                factory[field] = json.loads(request.query_params[field])
            except json.JSONDecodeError as error:
                raise ValueError(f"query field {field!r} is not JSON") from error
    return db.sketch(name, **factory)


def _router(
    family: str,
    operations: tuple[Operation, ...],
    manager_getter: Callable[[Any, str, Request], Any],
    invoke: Callable,
) -> APIRouter:
    router = APIRouter()
    for op in operations:
        router.add_api_route(
            "/{name}" + op.path,
            _collection_handler(op, manager_getter, invoke),
            methods=[op.method],
            name=f"{family}_{op.name}",
        )
    return router


def create_app(db: "AsyncBeaverDB", *, api_key: str | None = None) -> FastAPI:
    """Build the HTTP app around a connected native database.

    ``api_key`` enables bearer authentication for every route. Omitting it
    leaves the app unauthenticated, as 2.5 did; callers should pass one for
    anything reachable beyond the current host.
    """
    app = FastAPI(title="beaver", version=__version__)
    app.state.beaver_db = db
    if api_key:
        app.add_middleware(BearerAuthMiddleware, expected=api_key)
    app.add_exception_handler(Exception, _to_error_envelope)
    app.include_router(
        _router("dict", DICT_OPERATIONS, _dict_manager, _invoke_dict),
        prefix="/dicts",
        tags=["dicts"],
    )
    app.include_router(
        _router("list", LIST_OPERATIONS, _list_manager, _invoke_list),
        prefix="/lists",
        tags=["lists"],
    )
    app.include_router(
        _router("queue", QUEUE_OPERATIONS, _queue_manager, _invoke_queue),
        prefix="/queues",
        tags=["queues"],
    )
    app.include_router(
        _router("log", LOG_OPERATIONS, _log_manager, _invoke_log),
        prefix="/logs",
        tags=["logs"],
    )
    app.include_router(
        _router("sketch", SKETCH_OPERATIONS, _sketch_manager, _invoke_sketch),
        prefix="/sketches",
        tags=["sketches"],
    )
    app.include_router(
        _router("blob", BLOB_OPERATIONS, _blob_manager, _invoke_blob),
        prefix="/blobs",
        tags=["blobs"],
    )
    app.include_router(
        _router("docs", DOCS_OPERATIONS, _docs_manager, _invoke_docs),
        prefix="/docs",
        tags=["docs"],
    )
    app.include_router(
        _router("vector", VECTOR_OPERATIONS, _vector_manager, _invoke_vector),
        prefix="/vectors",
        tags=["vectors"],
    )
    return app


__all__ = ["BearerAuthMiddleware", "create_app"]
