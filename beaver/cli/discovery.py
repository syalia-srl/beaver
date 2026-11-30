"""Build a typer app for a manager class by introspecting @expose'd methods."""

from __future__ import annotations

import asyncio
import json
import sys
from typing import Callable

import typer

from ..api import EndpointMeta


def _read_json_value(raw: str | None) -> object:
    """Decode a CLI-supplied JSON value. '-' reads from stdin."""
    if raw is None:
        return None
    if raw == "-":
        raw = sys.stdin.read()
    return json.loads(raw)


def _build_command(method_name: str, meta: EndpointMeta, manager_accessor: Callable):
    """Return a typer-friendly function that invokes the manager method and prints JSON.

    Each command relies on ctx.obj carrying both the connection and the manager
    instance name, so commands accept only the per-method args.
    """
    # --- dict shapes ---
    if method_name == "set" and meta.path == "/{key}":

        def cmd(
            ctx: typer.Context,
            key: str,
            value: str = typer.Argument(None),
            ttl_seconds: float | None = typer.Option(None, "--ttl"),
        ):
            decoded = _read_json_value(value)
            _run(
                ctx,
                manager_accessor,
                method_name,
                key=key,
                value=decoded,
                ttl_seconds=ttl_seconds,
            )

    elif method_name == "pop" and meta.path == "/{key}/pop":

        def cmd(
            ctx: typer.Context,
            key: str,
            default: str = typer.Option(None, "--default"),
        ):
            decoded = _read_json_value(default)
            _run(ctx, manager_accessor, method_name, key=key, default=decoded)

    elif method_name == "fetch":

        def cmd(
            ctx: typer.Context,
            key: str,
            default: str = typer.Option(None, "--default"),
        ):
            decoded = _read_json_value(default)
            _run(ctx, manager_accessor, method_name, key=key, default=decoded)

    elif method_name in ("get", "delete", "contains") and "{key}" in meta.path:

        def cmd(ctx: typer.Context, key: str):
            _run(ctx, manager_accessor, method_name, key=key)

    # --- list shapes (path carries {index}) ---
    elif method_name == "get" and "{index}" in meta.path:

        def cmd(ctx: typer.Context, index: int):
            _run(ctx, manager_accessor, method_name, index=index)

    elif method_name == "delete" and "{index}" in meta.path:

        def cmd(ctx: typer.Context, index: int):
            _run(ctx, manager_accessor, method_name, index=index)

    elif method_name == "set" and "{index}" in meta.path:

        def cmd(ctx: typer.Context, index: int, value: str = typer.Argument(None)):
            decoded = _read_json_value(value)
            _run(ctx, manager_accessor, method_name, index=index, value=decoded)

    elif method_name == "contains" and meta.path == "/contains":

        def cmd(ctx: typer.Context, value: str = typer.Argument(None)):
            decoded = _read_json_value(value)
            _run(ctx, manager_accessor, method_name, value=decoded)

    # --- sketch shapes (the item is one JSON value) ---
    elif method_name == "add" and meta.path == "/item/add":

        def cmd(ctx: typer.Context, item: str = typer.Argument(None)):
            decoded = _read_json_value(item)
            _run(ctx, manager_accessor, method_name, item=decoded)

    elif method_name == "contains" and meta.path == "/item/contains":

        def cmd(ctx: typer.Context, item: str = typer.Argument(None)):
            decoded = _read_json_value(item)
            _run(ctx, manager_accessor, method_name, item=decoded)

    elif method_name in ("push", "prepend"):

        def cmd(ctx: typer.Context, value: str = typer.Argument(None)):
            decoded = _read_json_value(value)
            _run(ctx, manager_accessor, method_name, value=decoded)

    elif method_name == "insert":

        def cmd(ctx: typer.Context, index: int, value: str = typer.Argument(None)):
            decoded = _read_json_value(value)
            _run(ctx, manager_accessor, method_name, index=index, value=decoded)

    elif method_name in ("pop", "deque") and "{key}" not in meta.path:

        def cmd(ctx: typer.Context):
            _run(ctx, manager_accessor, method_name)

    # --- log shapes ---
    elif method_name == "log":

        def cmd(
            ctx: typer.Context,
            data: str = typer.Argument(None),
            timestamp: float | None = typer.Option(None, "--timestamp"),
        ):
            decoded = _read_json_value(data)
            _run(
                ctx,
                manager_accessor,
                method_name,
                data=decoded,
                timestamp=timestamp,
            )

    elif method_name == "range":

        def cmd(
            ctx: typer.Context,
            start: float | None = typer.Option(None, "--start"),
            end: float | None = typer.Option(None, "--end"),
            limit: int | None = typer.Option(None, "--limit"),
        ):
            _run(
                ctx,
                manager_accessor,
                method_name,
                start=start,
                end=end,
                limit=limit,
            )

    # --- queue shapes ---
    elif method_name == "put":

        def cmd(
            ctx: typer.Context,
            data: str = typer.Argument(None),
            priority: float = typer.Option(..., "--priority"),
        ):
            decoded = _read_json_value(data)
            _run(ctx, manager_accessor, method_name, data=decoded, priority=priority)

    elif method_name == "peek":

        def cmd(ctx: typer.Context):
            _run(ctx, manager_accessor, method_name)

    elif method_name == "get" and meta.path == "/get":  # queue.get

        def cmd(
            ctx: typer.Context,
            block: bool = typer.Option(True, "--block/--no-block"),
            timeout: float | None = typer.Option(None, "--timeout"),
        ):
            _run(ctx, manager_accessor, method_name, block=block, timeout=timeout)

    # --- shared no-arg shapes ---
    elif method_name in ("count", "clear", "indexes"):

        def cmd(ctx: typer.Context):
            _run(ctx, manager_accessor, method_name)

    else:
        raise NotImplementedError(f"No CLI shape for {method_name} (path={meta.path})")

    cmd.__name__ = meta.cli_name
    cmd.__doc__ = meta.cli_help
    return cmd


def _run(ctx: typer.Context, manager_accessor: Callable, method_name: str, **kwargs):
    conn = ctx.obj["conn"]
    name = ctx.obj["instance_name"]
    raw = ctx.obj.get("raw", False)
    factory = ctx.obj.get("factory") or {}
    mgr = manager_accessor(conn, name, **factory)
    _invoke_and_print(mgr, method_name, raw, **kwargs)


def _jsonify(result):
    """NamedTuples (e.g. QueueItem, LogEntry) JSON-dump as arrays; surface as dicts, recursively."""
    if result is None:
        return None
    if isinstance(result, tuple) and hasattr(result, "_asdict"):
        return {k: _jsonify(v) for k, v in result._asdict().items()}
    if isinstance(result, list):
        return [_jsonify(x) for x in result]
    return result


def _invoke_and_print(manager, method_name: str, raw: bool, **kwargs):
    """Call `manager.method_name(**kwargs)`. Manager may be sync (BeaverBridge) or async."""
    method = getattr(manager, method_name)
    result = method(**kwargs)
    if asyncio.iscoroutine(result):
        result = asyncio.new_event_loop().run_until_complete(result)
    if result is None:
        return
    result = _jsonify(result)
    if raw:
        print(json.dumps(result))
    else:
        print(json.dumps(result, indent=2))


def build_typer_for(
    manager_cls,
    manager_accessor: Callable,
    context_key: str,
    group_callback: Callable | None = None,
) -> typer.Typer:
    """Walk @expose'd methods on manager_cls; register one typer command per method.

    The returned Typer group's callback takes a positional `name` argument (the
    manager instance name, e.g. dict/list/queue name) and stashes it in
    ctx.obj["instance_name"]. Commands read it from ctx.obj. Pass
    `group_callback` when the manager also needs options of its own, such as a
    sketch's capacity and error rate.
    """
    app = typer.Typer(no_args_is_help=True)

    if group_callback is not None:
        app.callback()(group_callback)
    else:

        @app.callback()
        def _group(ctx: typer.Context, name: str):
            if ctx.obj is None:
                ctx.obj = {}
            ctx.obj["instance_name"] = name
            ctx.obj[context_key] = name

    for method_name in dir(manager_cls):
        method = getattr(manager_cls, method_name, None)
        meta: EndpointMeta | None = getattr(method, "__beaver_endpoint__", None)
        if meta is None:
            continue
        cmd = _build_command(method_name, meta, manager_accessor)
        app.command(name=meta.cli_name, help=meta.cli_help)(cmd)
    return app
