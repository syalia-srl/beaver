"""Build the 3.0 CLI groups from :mod:`beaver.api` and run one operation.

Every wire operation in the registry gets a command with the 2.5 name and
option shape. The two C14 local-only families that have a file-level CLI shape
(``blob`` and ``docs`` ``dump``/``load``) are registered beside their routes;
a remote call reaches the client stub, raises ``LocalOnlyError`` and exits
non-zero before any request is sent.
"""

from __future__ import annotations

import asyncio
import inspect
import json
import os
import sys
from base64 import b64decode, b64encode
from contextlib import asynccontextmanager
from dataclasses import asdict, is_dataclass
from pathlib import Path
from typing import Any, Callable

import typer
from pydantic import BaseModel

import beaver
from beaver.api import (
    BLOB_LOCAL_ONLY,
    DOCS_LOCAL_ONLY,
    Operation,
)
from beaver.queries import Filter


def _read_json(raw: str | None) -> object:
    """Decode a CLI JSON value. ``-`` reads the whole of stdin."""
    if raw is None:
        return None
    if raw == "-":
        raw = sys.stdin.read()
    try:
        return json.loads(raw)
    except json.JSONDecodeError as error:
        raise typer.BadParameter(f"invalid JSON: {error}") from error


def _jsonable(value):
    """Turn models, rows, bytes and containers into JSON-safe values."""
    if value is None or isinstance(value, (str, int, float, bool)):
        return value
    if isinstance(value, bytes):
        return b64encode(value).decode("ascii")
    if isinstance(value, BaseModel):
        return value.model_dump(mode="json")
    if isinstance(value, tuple) and hasattr(value, "_asdict"):
        return {key: _jsonable(item) for key, item in value._asdict().items()}
    if is_dataclass(value) and not isinstance(value, type):
        return {key: _jsonable(item) for key, item in asdict(value).items()}
    if isinstance(value, (list, tuple)):
        return [_jsonable(item) for item in value]
    if isinstance(value, dict):
        return {str(key): _jsonable(item) for key, item in value.items()}
    return value


def _emit(ctx: typer.Context, value) -> None:
    """Print JSON exactly as 2.5 did: nothing for ``None``, one line for ``--raw``."""
    if value is None:
        return
    payload = _jsonable(value)
    if ctx.obj.get("raw", False):
        typer.echo(json.dumps(payload))
    else:
        typer.echo(json.dumps(payload, indent=2))


def _run(coro):
    """Run one async operation and map every typed failure to exit code 1."""
    try:
        return asyncio.run(coro)
    except Exception as error:  # LocalOnlyError, KeyError, HTTP and native errors
        typer.secho(f"error: {error}", fg="red", err=True)
        raise typer.Exit(code=1) from error


@asynccontextmanager
async def _connection(ctx: typer.Context):
    obj = ctx.obj or {}
    if obj.get("db") is not None:
        source = obj["db"]
    elif obj.get("url") is not None:
        source = obj["url"]
    else:  # the root callback already refused this case
        raise typer.BadParameter("Pass exactly one of --db or --url")
    db = beaver.connect(source, sync=False, api_key=obj.get("api_key"))
    try:
        if isinstance(db, beaver.AsyncBeaverDB):
            await db.connect()
        yield db
    finally:
        await db.close()


async def _operation(ctx, family, method, *, factory=None, args=(), **kwargs):
    async with _connection(ctx) as db:
        manager = getattr(db, family)(ctx.obj["instance"], **(factory or {}))
        result = getattr(manager, method)(*args, **kwargs)
        if inspect.isawaitable(result):
            result = await result
        if hasattr(result, "__aiter__"):
            result = [item async for item in result]
        return result


def _invoke(ctx, family, method, *, factory=None, args=(), **kwargs):
    return _run(_operation(ctx, family, method, factory=factory, args=args, **kwargs))


def _read_bytes(data: str | None, file: Path | None) -> bytes:
    """Read binary input from ``--file`` or from a JSON scalar."""
    if file is not None:
        try:
            if str(file) == "-":
                return sys.stdin.buffer.read()
            return Path(file).read_bytes()
        except OSError as error:
            raise typer.BadParameter(str(error)) from error
    if data is None:
        return b""
    value = _read_json(data)
    if isinstance(value, str):
        return value.encode("utf-8")
    if isinstance(value, dict) and set(value) == {"base64"}:
        try:
            return b64decode(value["base64"], validate=True)
        except Exception as error:
            raise typer.BadParameter(f"invalid base64: {error}") from error
    raise typer.BadParameter(
        'blob data must be a JSON string or {"base64": "..."}; use --file for raw bytes'
    )


def _metadata(raw: str | None) -> dict | None:
    value = _read_json(raw)
    if value is None:
        return None
    if not isinstance(value, dict):
        raise typer.BadParameter("--metadata must be a JSON object")
    return value


def _filters(raw: str | None) -> list[Filter] | None:
    value = _read_json(raw)
    if value is None:
        return None
    if not isinstance(value, list):
        raise typer.BadParameter("--where must be a JSON array of filters")
    filters = []
    for item in value:
        if not isinstance(item, dict) or set(item) != {"path", "operator", "value"}:
            raise typer.BadParameter("each filter needs path, operator and value")
        filters.append(Filter(item["path"], item["operator"], item["value"]))
    return filters


def _ids(raw: str) -> list[str]:
    value = _read_json(raw)
    if not isinstance(value, list) or not all(isinstance(item, str) for item in value):
        raise typer.BadParameter("expected a JSON array of document ids")
    return value


def _json_array(raw: str, label: str) -> list:
    value = _read_json(raw)
    if not isinstance(value, list):
        raise typer.BadParameter(f"{label} must be a JSON array")
    return value


# --- command shapes -------------------------------------------------------


def _shape(family: str, operation: Operation):
    """Return the Typer callback for one registry row.

    The lookup is explicit on purpose: a new registry row without a CLI shape
    fails at import, exactly as the 2.5 discovery raised for an unknown shape.
    """

    name = operation.name

    if family == "dict":
        if name == "set":

            def cmd(
                ctx: typer.Context,
                key: str,
                value: str | None = typer.Argument(None),
                ttl: float | None = typer.Option(None, "--ttl"),
            ):
                _emit(
                    ctx,
                    _invoke(
                        ctx,
                        family,
                        name,
                        key=key,
                        value=_read_json(value),
                        ttl_seconds=ttl,
                    ),
                )

        elif name == "pop":

            def cmd(
                ctx: typer.Context,
                key: str,
                default: str | None = typer.Option(None, "--default"),
            ):
                _emit(
                    ctx,
                    _invoke(ctx, family, name, key=key, default=_read_json(default)),
                )

        elif name == "fetch":

            def cmd(
                ctx: typer.Context,
                key: str,
                default: str | None = typer.Option(None, "--default"),
            ):
                _emit(
                    ctx,
                    _invoke(ctx, family, name, key=key, default=_read_json(default)),
                )

        elif name in ("get", "delete", "contains"):

            def cmd(ctx: typer.Context, key: str):
                _emit(ctx, _invoke(ctx, family, name, key=key))

        elif name in ("clear", "count"):

            def cmd(ctx: typer.Context):
                _emit(ctx, _invoke(ctx, family, name))

        else:
            raise NotImplementedError(f"No CLI shape for dict.{name}")

    elif family == "list":
        if name in ("get", "delete"):

            def cmd(ctx: typer.Context, index: int):
                _emit(ctx, _invoke(ctx, family, name, index=index))

        elif name in ("set", "insert"):

            def cmd(
                ctx: typer.Context,
                index: int,
                value: str | None = typer.Argument(None),
            ):
                _emit(
                    ctx,
                    _invoke(ctx, family, name, index=index, value=_read_json(value)),
                )

        elif name in ("push", "prepend", "contains"):

            def cmd(ctx: typer.Context, value: str | None = typer.Argument(None)):
                _emit(ctx, _invoke(ctx, family, name, value=_read_json(value)))

        elif name in ("clear", "count", "pop", "deque"):

            def cmd(ctx: typer.Context):
                _emit(ctx, _invoke(ctx, family, name))

        else:
            raise NotImplementedError(f"No CLI shape for list.{name}")

    elif family == "queue":
        if name == "put":

            def cmd(
                ctx: typer.Context,
                data: str | None = typer.Argument(None),
                priority: float = typer.Option(..., "--priority"),
            ):
                _emit(
                    ctx,
                    _invoke(
                        ctx, family, name, data=_read_json(data), priority=priority
                    ),
                )

        elif name == "get":

            def cmd(
                ctx: typer.Context,
                block: bool = typer.Option(True, "--block/--no-block"),
                timeout: float | None = typer.Option(None, "--timeout"),
            ):
                _emit(
                    ctx,
                    _invoke(ctx, family, name, block=block, timeout=timeout),
                )

        elif name in ("peek",):

            def cmd(ctx: typer.Context):
                _emit(ctx, _invoke(ctx, family, name))

        elif name in ("clear", "count"):

            def cmd(ctx: typer.Context):
                _emit(ctx, _invoke(ctx, family, name))

        else:
            raise NotImplementedError(f"No CLI shape for queue.{name}")

    elif family == "log":
        if name == "log":

            def cmd(
                ctx: typer.Context,
                data: str | None = typer.Argument(None),
                timestamp: float | None = typer.Option(None, "--timestamp"),
            ):
                _emit(
                    ctx,
                    _invoke(
                        ctx,
                        family,
                        name,
                        data=_read_json(data),
                        timestamp=timestamp,
                    ),
                )

        elif name == "range":

            def cmd(
                ctx: typer.Context,
                start: float | None = typer.Option(None, "--start"),
                end: float | None = typer.Option(None, "--end"),
                limit: int | None = typer.Option(None, "--limit"),
            ):
                _emit(
                    ctx,
                    _invoke(ctx, family, name, start=start, end=end, limit=limit),
                )

        elif name in ("clear", "count", "indexes"):

            def cmd(ctx: typer.Context):
                _emit(ctx, _invoke(ctx, family, name))

        else:
            raise NotImplementedError(f"No CLI shape for log.{name}")

    elif family == "sketch":
        if name in ("add", "contains"):

            def cmd(ctx: typer.Context, item: str | None = typer.Argument(None)):
                _emit(ctx, _invoke(ctx, family, name, item=_read_json(item)))

        elif name in ("clear", "count"):

            def cmd(ctx: typer.Context):
                _emit(ctx, _invoke(ctx, family, name))

        else:
            raise NotImplementedError(f"No CLI shape for sketch.{name}")

    elif family == "blob":
        if name == "put":

            def cmd(
                ctx: typer.Context,
                key: str,
                data: str | None = typer.Argument(None),
                file: Path | None = typer.Option(None, "--file"),
                metadata: str | None = typer.Option(None, "--metadata"),
            ):
                _emit(
                    ctx,
                    _invoke(
                        ctx,
                        family,
                        name,
                        key=key,
                        data=_read_bytes(data, file),
                        metadata=_metadata(metadata),
                    ),
                )

        elif name == "set":

            def cmd(
                ctx: typer.Context,
                key: str,
                data: str | None = typer.Argument(None),
                file: Path | None = typer.Option(None, "--file"),
            ):
                _emit(
                    ctx,
                    _invoke(ctx, family, name, key=key, data=_read_bytes(data, file)),
                )

        elif name == "get":

            def cmd(
                ctx: typer.Context,
                key: str,
                output: Path | None = typer.Option(None, "--output", "-o"),
            ):
                result = _invoke(ctx, family, name, key=key)
                if output is None:
                    _emit(ctx, result)
                else:
                    Path(output).write_bytes(result)

        elif name in ("contains", "delete", "fetch"):

            def cmd(ctx: typer.Context, key: str):
                _emit(ctx, _invoke(ctx, family, name, key=key))

        elif name in ("clear", "count", "keys", "items"):

            def cmd(ctx: typer.Context):
                _emit(ctx, _invoke(ctx, family, name))

        else:
            raise NotImplementedError(f"No CLI shape for blob.{name}")

    elif family == "docs":
        if name == "index":

            def cmd(
                ctx: typer.Context,
                body: str | None = typer.Argument(None),
                id: str | None = typer.Option(None, "--id"),
                fts: bool = typer.Option(True, "--fts/--no-fts"),
                fuzzy: bool = typer.Option(False, "--fuzzy"),
            ):
                _emit(
                    ctx,
                    _invoke(
                        ctx,
                        family,
                        name,
                        id=id,
                        body=_read_json(body),
                        fts=fts,
                        fuzzy=fuzzy,
                    ),
                )

        elif name == "get":

            def cmd(ctx: typer.Context, id: str):
                _emit(ctx, _invoke(ctx, family, name, id=id))

        elif name == "get_many":

            def cmd(ctx: typer.Context, ids: str):
                _emit(ctx, _invoke(ctx, family, name, ids=_ids(ids)))

        elif name in ("drop",):

            def cmd(ctx: typer.Context, id: str):
                _emit(ctx, _invoke(ctx, family, name, id_or_document=id))

        elif name == "search":

            def cmd(
                ctx: typer.Context,
                query: str | None = typer.Argument(None),
                on: list[str] | None = typer.Option(None, "--on"),
                fuzzy: bool = typer.Option(False, "--fuzzy"),
                where: str | None = typer.Option(None, "--where"),
                sort: str | None = typer.Option(None, "--sort"),
                limit: int | None = typer.Option(None, "--limit"),
                offset: int | None = typer.Option(None, "--offset"),
            ):
                _emit(
                    ctx,
                    _invoke(
                        ctx,
                        family,
                        name,
                        query=query,
                        on=on,
                        fuzzy=fuzzy,
                        where=_filters(where),
                        sort=_read_json(sort),
                        limit=limit,
                        offset=offset,
                    ),
                )

        elif name in ("clear", "count"):

            def cmd(ctx: typer.Context):
                _emit(ctx, _invoke(ctx, family, name))

        else:
            raise NotImplementedError(f"No CLI shape for docs.{name}")

    elif family == "vectors":
        if name == "set":

            def cmd(
                ctx: typer.Context,
                id: str,
                vector: str,
                metadata: str | None = typer.Option(None, "--metadata"),
            ):
                _emit(
                    ctx,
                    _invoke(
                        ctx,
                        family,
                        name,
                        args=(id, _json_array(vector, "vector"), _metadata(metadata)),
                    ),
                )

        elif name == "get":

            def cmd(ctx: typer.Context, id: str):
                _emit(ctx, _invoke(ctx, family, name, args=(id,)))

        elif name == "delete":

            def cmd(ctx: typer.Context, id: str):
                _emit(ctx, _invoke(ctx, family, name, args=(id,)))

        elif name == "near":

            def cmd(
                ctx: typer.Context,
                vector: str,
                k: int = typer.Option(10, "--k"),
                candidate_ids: str | None = typer.Option(None, "--candidate-ids"),
                where: str | None = typer.Option(None, "--where"),
                recall: float | None = typer.Option(None, "--recall"),
                exact: bool = typer.Option(False, "--exact"),
            ):
                hits, stats = _invoke(
                    ctx,
                    family,
                    name,
                    query=_json_array(vector, "vector"),
                    k=k,
                    candidate_ids=(
                        _ids(candidate_ids) if candidate_ids is not None else None
                    ),
                    filters=_filters(where),
                    recall=recall,
                    exact=exact,
                )
                _emit(ctx, {"hits": hits, "stats": stats})

        elif name in ("clear", "count"):

            def cmd(ctx: typer.Context):
                _emit(ctx, _invoke(ctx, family, name))

        else:
            raise NotImplementedError(f"No CLI shape for vectors.{name}")

    else:  # pragma: no cover - the families are fixed
        raise NotImplementedError(f"No CLI family {family}")

    cmd.__name__ = name
    return cmd


# --- local-only file operations -------------------------------------------


def _dump_command(family: str):
    def run(ctx, format, output, indent, payload):
        kwargs: dict[str, Any] = {"format": format, "indent": indent}
        if family == "blob":
            kwargs["payload"] = payload
        if output is None:
            _emit(ctx, _invoke(ctx, family, "dump", **kwargs))
            return

        target = Path(output)
        temporary = target.with_name(f".{target.name}.{os.getpid()}.tmp")

        async def dump():
            # Write beside the target and publish only a complete dump, so a
            # refused remote dump leaves no file behind.
            try:
                async with _connection(ctx) as db:
                    manager = getattr(db, family)(ctx.obj["instance"])
                    with temporary.open("w", encoding="utf-8") as stream:
                        await manager.dump(fp=stream, **kwargs)
                temporary.replace(target)
            finally:
                temporary.unlink(missing_ok=True)

        _run(dump())

    if family == "blob":

        def cmd(
            ctx: typer.Context,
            format: str = typer.Option("json", "--format"),
            output: Path | None = typer.Option(None, "--output", "-o"),
            indent: int = typer.Option(2, "--indent"),
            payload: bool = typer.Option(
                False, "--payload/--no-payload", help="Include blob bytes as base64."
            ),
        ):
            run(ctx, format, output, indent, payload)

    else:

        def cmd(
            ctx: typer.Context,
            format: str = typer.Option("json", "--format"),
            output: Path | None = typer.Option(None, "--output", "-o"),
            indent: int = typer.Option(2, "--indent"),
        ):
            run(ctx, format, output, indent, None)

    return cmd


def _load_command(family: str):
    def cmd(
        ctx: typer.Context,
        file: Path = typer.Option(..., "--file"),
        format: str = typer.Option("json", "--format"),
        strategy: str = typer.Option("overwrite", "--strategy"),
    ):
        async def run():
            async with _connection(ctx) as db:
                manager = getattr(db, family)(ctx.obj["instance"])
                if str(file) == "-":
                    await manager.load(sys.stdin, format=format, strategy=strategy)
                else:
                    with Path(file).open(encoding="utf-8") as stream:
                        await manager.load(stream, format=format, strategy=strategy)

        _run(run())

    return cmd


_LOCAL_ONLY = {
    "blob": {"dump": _dump_command("blob"), "load": _load_command("blob")},
    "docs": {"dump": _dump_command("docs"), "load": _load_command("docs")},
}
_LOCAL_ONLY_DECLARED = {"blob": BLOB_LOCAL_ONLY, "docs": DOCS_LOCAL_ONLY}


# --- group construction ---------------------------------------------------


def _default_callback(ctx: typer.Context, name: str):
    if ctx.obj is None:
        ctx.obj = {}
    ctx.obj["instance"] = name
    ctx.obj["factory"] = {}


def build_group(
    family: str,
    operations: tuple[Operation, ...],
    *,
    callback: Callable | None = None,
) -> typer.Typer:
    """Build one Typer group from the explicit registry rows for ``family``."""
    app = typer.Typer(no_args_is_help=True)
    app.callback()(callback or _default_callback)
    for operation in operations:
        app.command(
            name=operation.name,
            help=_HELP.get((family, operation.name)),
        )(_shape(family, operation))

    for name, command in _LOCAL_ONLY.get(family, {}).items():
        declaration = _LOCAL_ONLY_DECLARED[family]
        if name not in declaration:  # the registry and the CLI cannot drift
            raise RuntimeError(f"{family}.{name} is not declared local-only")
        app.command(name=name, help=declaration[name])(command)
    return app


_HELP = {
    ("dict", "clear"): "Remove all keys.",
    ("dict", "contains"): "Check whether a key exists.",
    ("dict", "count"): "Return the number of keys.",
    ("dict", "delete"): "Delete a key.",
    ("dict", "fetch"): "Get a key, returning a default if missing.",
    ("dict", "get"): "Get the value for a key.",
    ("dict", "pop"): "Remove and return a key, or default if missing.",
    ("dict", "set"): "Set a value for a key.",
    ("list", "clear"): "Clear all items.",
    ("list", "contains"): "Check if an item exists.",
    ("list", "count"): "Return the number of items.",
    ("list", "delete"): "Delete the item at an index.",
    ("list", "deque"): "Remove and return the first item.",
    ("list", "get"): "Retrieve an item at an index.",
    ("list", "insert"): "Insert an item at an index.",
    ("list", "pop"): "Remove and return the last item.",
    ("list", "prepend"): "Prepend an item to the beginning.",
    ("list", "push"): "Push an item to the end.",
    ("list", "set"): "Set the value at an index.",
    ("queue", "clear"): "Clear all items.",
    ("queue", "count"): "Return the number of items.",
    ("queue", "get"): "Get and remove the next item.",
    ("queue", "peek"): "Peek at the next item.",
    ("queue", "put"): "Put an item in the queue.",
    ("log", "clear"): "Clear all entries.",
    ("log", "count"): "Return the number of entries.",
    ("log", "indexes"): "Show declared field indexes and whether they are complete.",
    ("log", "log"): "Append an entry to the log.",
    ("log", "range"): "List entries within a time range.",
    ("sketch", "add"): "Add an item to the sketch.",
    ("sketch", "clear"): "Clear the sketch.",
    ("sketch", "contains"): "Check whether the sketch may contain an item.",
    ("sketch", "count"): "Return the estimated distinct count.",
    ("blob", "clear"): "Remove every blob.",
    ("blob", "contains"): "Check whether a key exists.",
    ("blob", "count"): "Return the number of blobs.",
    ("blob", "delete"): "Delete a blob.",
    ("blob", "fetch"): "Return a blob with its metadata, bytes as base64.",
    ("blob", "get"): "Return a blob's bytes as base64, or write raw bytes to --output.",
    ("blob", "items"): "List key and base64 payload pairs.",
    ("blob", "keys"): "List keys in insertion order.",
    ("blob", "put"): "Store bytes from --file or a JSON string.",
    ("blob", "set"): "Replace a blob's bytes from --file or a JSON string.",
    ("docs", "clear"): "Remove every document.",
    ("docs", "count"): "Return the number of documents.",
    ("docs", "get"): "Return one document by id.",
    ("docs", "get_many"): "Return the documents named by a JSON id array.",
    ("docs", "index"): "Insert or replace a document from a JSON body.",
    ("docs", "search"): "Search documents, with filters, sort and paging.",
    ("vectors", "clear"): "Remove every vector.",
    ("vectors", "count"): "Return the number of vectors.",
    ("vectors", "delete"): "Delete one vector.",
    ("vectors", "get"): "Return one vector with its metadata.",
    ("vectors", "near"): "Return the nearest vectors and the search statistics.",
    ("vectors", "set"): "Store a vector from a JSON float array.",
}

__all__ = ["build_group"]
