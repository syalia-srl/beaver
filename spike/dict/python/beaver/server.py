"""FastAPI app factory for the released remote dictionary surface.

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
from typing import TYPE_CHECKING, Any

from fastapi import APIRouter, FastAPI, Request
from fastapi.responses import JSONResponse
from starlette.middleware.base import BaseHTTPMiddleware

from . import __version__
from .api import DICT_OPERATIONS, DictOperation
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


def _path_arguments(op: DictOperation, params: dict[str, Any]) -> dict[str, Any]:
    return {field: params[field] for field in op.path_fields}


def _query_arguments(op: DictOperation, params: Any) -> dict[str, Any]:
    arguments: dict[str, Any] = {}
    for field in op.query_fields:
        if field in params:
            try:
                arguments[field] = json.loads(params[field])
            except json.JSONDecodeError as error:
                raise ValueError(f"query field {field!r} is not JSON") from error
    return arguments


async def _body_arguments(op: DictOperation, request: Request) -> dict[str, Any]:
    raw = await request.body()
    if not raw:
        body: dict[str, Any] = {}
    else:
        body = json.loads(raw)
        if not isinstance(body, dict):
            raise ValueError("request body must be a JSON object")
    if op.name == "set" and "value" not in body:
        raise ValueError("set requires a value field")
    return {field: body[field] for field in op.body_fields if field in body}


async def _invoke_dict(manager, op: DictOperation, arguments: dict[str, Any]):
    """Call one registry operation explicitly, never by attribute name."""
    if op.name == "set":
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


def _dict_handler(op: DictOperation):
    async def handler(request: Request):
        try:
            db = request.app.state.beaver_db
            name = request.path_params["name"]
            # A secret never travels in a URL; the client sends this header.
            secret = request.headers.get("x-beaver-secret")
            manager = db.dict(name, secret=secret)
            arguments = _path_arguments(op, request.path_params)
            arguments.update(_query_arguments(op, request.query_params))
            arguments.update(await _body_arguments(op, request))
            return await _invoke_dict(manager, op, arguments)
        except Exception as exc:
            # Catch here rather than in ServerErrorMiddleware: Starlette sends
            # the handler's response and then re-raises, which makes a client
            # see a closed connection instead of the typed envelope.
            return _error_response(exc)

    return handler


def _dict_router() -> APIRouter:
    router = APIRouter()
    for op in DICT_OPERATIONS:
        router.add_api_route(
            "/{name}" + op.path,
            _dict_handler(op),
            methods=[op.method],
            name=f"dict_{op.name}",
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
    app.include_router(_dict_router(), prefix="/dicts", tags=["dicts"])
    return app


__all__ = ["BearerAuthMiddleware", "create_app"]
