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
from typing import TYPE_CHECKING, Any, Callable

from fastapi import APIRouter, FastAPI, Request
from fastapi.responses import JSONResponse
from starlette.middleware.base import BaseHTTPMiddleware

from . import __version__
from .api import (
    DICT_OPERATIONS,
    LIST_OPERATIONS,
    LOG_OPERATIONS,
    QUEUE_OPERATIONS,
    SKETCH_OPERATIONS,
    Operation,
)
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
    """Return the released JSON shape: named tuples become objects."""
    if result is None:
        return None
    if isinstance(result, tuple) and hasattr(result, "_asdict"):
        return {key: _jsonify_result(value) for key, value in result._asdict().items()}
    if isinstance(result, list):
        return [_jsonify_result(value) for value in result]
    return result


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
    return app


__all__ = ["BearerAuthMiddleware", "create_app"]
