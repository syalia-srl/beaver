"""beaver CLI root: --db / --url / --api-key / --raw, plus `serve` and `migrate`.

The grammar is the released 2.5 one:

    beaver [OPTIONS] GROUP NAME COMMAND [ARGS]...

``--db`` selects the native local engine and ``--url`` selects the remote
client; exactly one is required. ``--raw`` prints one JSON line instead of the
pretty form. The command groups come from the explicit 3.0 registry.
"""

from __future__ import annotations

import asyncio
import sys

import typer

import beaver
from beaver.api import (
    BLOB_OPERATIONS,
    DICT_OPERATIONS,
    DOCS_OPERATIONS,
    LIST_OPERATIONS,
    LOG_OPERATIONS,
    QUEUE_OPERATIONS,
    SKETCH_OPERATIONS,
    VECTOR_OPERATIONS,
)
from .commands import build_group


app = typer.Typer(no_args_is_help=True)


def _help_requested() -> bool:
    """A bare ``--help`` must not require a database connection."""
    return "--help" in sys.argv[1:]


@app.callback(invoke_without_command=True)
def root(
    ctx: typer.Context,
    db: str | None = typer.Option(None, "--db", help="Path to local SQLite file."),
    url: str | None = typer.Option(
        None, "--url", help="URL of a remote beaver server."
    ),
    api_key: str | None = typer.Option(
        None, "--api-key", help="Bearer token for remote server."
    ),
    raw: bool = typer.Option(
        False, "--raw", help="Strip pretty-print from JSON output."
    ),
    version: bool = typer.Option(
        False, "--version", help="Show the beaver version and exit."
    ),
):
    if version:
        typer.echo(f"beaver {beaver.__version__}")
        raise typer.Exit()
    if ctx.invoked_subcommand is None:
        typer.echo(ctx.get_help())
        raise typer.Exit()

    ctx.obj = {
        "db": db,
        "url": url,
        "api_key": api_key,
        "raw": raw,
    }
    if ctx.invoked_subcommand in ("serve", "migrate"):
        return
    if _help_requested():
        return
    if (db is None) == (url is None):
        raise typer.BadParameter("Pass exactly one of --db or --url")


@app.command()
def serve(
    db: str = typer.Option(..., "--db", help="Path to local SQLite file."),
    host: str = typer.Option("127.0.0.1", "--host"),
    port: int = typer.Option(8000, "--port"),
    api_key: str | None = typer.Option(None, "--api-key", envvar="BEAVER_API_KEY"),
):
    """Boot a beaver server backed by a local SQLite file."""
    try:
        import uvicorn

        from beaver.server import create_app
    except ModuleNotFoundError as error:  # the remote extra owns these
        typer.secho(
            f"error: the server needs the remote extra ({error})", fg="red", err=True
        )
        raise typer.Exit(code=1) from error

    async def run():
        database = await beaver.AsyncBeaverDB(db).connect()
        try:
            server = uvicorn.Server(
                uvicorn.Config(
                    create_app(database, api_key=api_key),
                    host=host,
                    port=port,
                )
            )
            await server.serve()
        finally:
            await database.close()

    try:
        asyncio.run(run())
    except OSError as error:
        typer.secho(f"error: {error}", fg="red", err=True)
        raise typer.Exit(code=1) from error


@app.command()
def migrate(
    source: str = typer.Argument(..., help="Path to the beaver 1.x database."),
    output: str | None = typer.Option(
        None, "--output", "-o", help="Destination path (default: <source>.migrated)."
    ),
    dry_run: bool = typer.Option(
        False, "--dry-run", help="Report what would be migrated; write nothing."
    ),
):
    """Migrate a beaver 1.x database to the 2.x schema.

    The source is opened read-only and is never modified. The migrated copy is
    written to a new file, so swapping it in stays an explicit, reversible step.
    """
    from beaver.migrate import (
        BeaverLegacySchemaError,
        format_report,
        migrate_database,
        plan_migration,
    )

    try:
        if dry_run:
            report = plan_migration(source)
        else:
            destination = output or f"{source}.migrated"
            report = asyncio.run(migrate_database(source, destination))
    except (
        BeaverLegacySchemaError,
        FileExistsError,
        FileNotFoundError,
        OSError,
    ) as exc:
        typer.secho(str(exc), fg="red", err=True)
        raise typer.Exit(code=1) from exc

    typer.echo(format_report(report))

    if not report.dry_run:
        typer.echo(
            "\nThe original is untouched. To adopt the migrated copy:\n"
            f"  mv {report.source} {report.source}.1x-backup\n"
            f"  mv {report.destination} {report.source}\n"
            "Keep the backup until you have verified the migration."
        )


def _dict_group(ctx: typer.Context, name: str):
    ctx.obj["instance"] = name
    ctx.obj["factory"] = {}


def _plain_group(ctx: typer.Context, name: str):
    ctx.obj["instance"] = name
    ctx.obj["factory"] = {}


def _sketch_group(
    ctx: typer.Context,
    name: str,
    capacity: int = typer.Option(
        1_000_000, "--capacity", help="Items the filter is sized for."
    ),
    error_rate: float = typer.Option(
        0.01, "--error-rate", help="False-positive and count error, both at once."
    ),
):
    ctx.obj["instance"] = name
    ctx.obj["factory"] = {"capacity": capacity, "error_rate": error_rate}


def _vectors_group(
    ctx: typer.Context,
    name: str,
    dim: int | None = typer.Option(None, "--dim", help="Vector dimension."),
    metric: str | None = typer.Option(None, "--metric", help="Distance metric."),
    exact_bytes: int | None = typer.Option(
        None, "--exact-bytes", help="Exact-search byte budget."
    ),
):
    ctx.obj["instance"] = name
    ctx.obj["factory"] = {
        key: value
        for key, value in (
            ("dim", dim),
            ("metric", metric),
            ("exact_bytes", exact_bytes),
        )
        if value is not None
    }


app.add_typer(
    build_group("dict", DICT_OPERATIONS, callback=_dict_group),
    name="dict",
)
app.add_typer(
    build_group("list", LIST_OPERATIONS, callback=_plain_group),
    name="list",
)
app.add_typer(
    build_group("queue", QUEUE_OPERATIONS, callback=_plain_group),
    name="queue",
)
app.add_typer(
    build_group("log", LOG_OPERATIONS, callback=_plain_group),
    name="log",
)
app.add_typer(
    build_group("sketch", SKETCH_OPERATIONS, callback=_sketch_group),
    name="sketch",
)
app.add_typer(
    build_group("blob", BLOB_OPERATIONS, callback=_plain_group),
    name="blob",
)
app.add_typer(
    build_group("docs", DOCS_OPERATIONS, callback=_plain_group),
    name="docs",
)
app.add_typer(
    build_group("vectors", VECTOR_OPERATIONS, callback=_vectors_group),
    name="vectors",
)


if __name__ == "__main__":
    app()
