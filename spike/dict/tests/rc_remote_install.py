#!/usr/bin/env python3
"""Prove one documented install extra works from the retained wheel alone.

Run with the interpreter whose environment holds the retained wheel::

    "$ENV/bin/python" tests/rc_remote_install.py \
        --mode cli-remote --wheel "$WHEEL" --base-python "$BASE/bin/python"

Each mode measures what the public install grammar promises:

``base``
    The wheel imports and owns the console script, but neither ``typer`` nor
    the HTTP stack is installed.
``cli``
    Local commands work; ``--url`` and ``serve`` refuse on the missing
    ``remote`` extra.
``remote``
    ``create_app`` serves on a real uvicorn socket, ``GET /openapi.json``
    answers with a bearer token, and the installed client writes and reads
    through it. There is no ``typer``, so the server starts through the
    Python API exactly as the ``remote`` extra documents.
``cli-remote``
    The same server through the installed ``beaver serve`` command.

In both server modes the process stops, then ``--base-python`` (an interpreter
with the base wheel and no HTTP stack) opens the same file and reads the
written value. That is the independent-persistence check.

No step reads a constraints file, passes ``--no-deps``, overlays a wheel or
puts the checkout on ``sys.path``: the environment is exactly what the
documented install command resolved.
"""

from __future__ import annotations

import argparse
import importlib.metadata
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

VERSION = "3.0.0rc1"
API_KEY = "clean-install-key"
WRONG_KEY = "not-the-key"
MODES = ("base", "cli", "remote", "cli-remote")

SERVER_SCRIPT = """\
import asyncio
import sys

import uvicorn

from beaver import AsyncBeaverDB
from beaver.server import create_app


async def main():
    db = await AsyncBeaverDB(sys.argv[1]).connect()
    try:
        app = create_app(db, api_key=sys.argv[3])
        config = uvicorn.Config(
            app, host="127.0.0.1", port=int(sys.argv[2]), log_level="warning"
        )
        await uvicorn.Server(config).serve()
    finally:
        await db.close()


asyncio.run(main())
"""


def clean_env() -> dict[str, str]:
    env = {
        key: value
        for key, value in os.environ.items()
        if key not in ("PYTHONPATH", "PYTHONHOME", "PYTHONSTARTUP")
    }
    env["NO_COLOR"] = "1"
    return env


def fail(message: str) -> None:
    print(f"FAIL: {message}", file=sys.stderr)
    raise SystemExit(1)


def run(command: list[str], *, timeout: int = 120):
    return subprocess.run(
        command,
        text=True,
        capture_output=True,
        env=clean_env(),
        cwd="/tmp",
        timeout=timeout,
    )


def has_module(python: str, module: str) -> bool:
    return run([python, "-c", f"import {module}"]).returncode == 0


def installed_versions() -> dict[str, str]:
    names = (
        "beaver-db",
        "fastapi",
        "starlette",
        "uvicorn",
        "httpx",
        "opentelemetry-api",
        "typer",
    )
    versions = {}
    for name in names:
        try:
            versions[name] = importlib.metadata.version(name)
        except importlib.metadata.PackageNotFoundError:
            versions[name] = None
    return versions


def check_identity(wheel: Path) -> dict[str, str]:
    import beaver

    distribution = importlib.metadata.distribution("beaver-db")
    package = Path(beaver.__file__).resolve()
    prefix = Path(sys.prefix).resolve()
    if distribution.version != VERSION:
        fail(f"installed beaver-db is {distribution.version}, expected {VERSION}")
    if beaver.__version__ != VERSION:
        fail(f"beaver.__version__ is {beaver.__version__}, expected {VERSION}")
    if not package.is_relative_to(prefix):
        fail(f"beaver imported outside the environment: {package}")
    if "site-packages" not in package.parts:
        fail(f"beaver is not a site-packages install: {package}")
    checkout = Path(__file__).resolve().parents[3]
    if package.is_relative_to(checkout):
        fail(f"the checkout shadowed the wheel: {package}")
    wheel_name = wheel.name
    if not wheel.is_file():
        fail(f"missing wheel {wheel}")
    return {
        "distribution": f"beaver-db {distribution.version}",
        "package": str(package),
        "wheel": wheel_name,
        "interpreter": sys.executable,
    }


def console_script() -> Path:
    script = Path(sys.executable).parent / "beaver"
    if not script.is_file():
        fail(f"the wheel did not install the console script at {script}")
    return script


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def http_status(url: str, token: str | None) -> tuple[int, bytes]:
    request = urllib.request.Request(url)
    if token is not None:
        request.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(request, timeout=5) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as error:
        return error.code, error.read()


def tail(path: Path, limit: int = 4000) -> str:
    text = path.read_text(errors="replace")
    return text[-limit:]


def wait_for_openapi(url: str, process: subprocess.Popen, log: Path) -> int:
    deadline = time.monotonic() + 40
    while time.monotonic() < deadline:
        if process.poll() is not None:
            fail(f"server exited before answering\n{tail(log)}")
        try:
            status, body = http_status(url, API_KEY)
            if status == 200:
                return status
            if status >= 500:
                fail(f"/openapi.json returned {status}: {body[:200]!r}\n{tail(log)}")
        except OSError:
            pass
        time.sleep(0.1)
    fail(f"server at {url} did not answer /openapi.json\n{tail(log)}")
    return 0


def write_and_read(url: str) -> None:
    import asyncio

    from beaver import connect

    async def exercise():
        async with connect(url, sync=False, api_key=API_KEY) as remote:
            values = remote.dict("clean-install")
            await values.set("answer", {"n": 42, "mode": "authenticated"})
            assert await values.get("answer") == {"n": 42, "mode": "authenticated"}
            assert await values.count() == 1

    asyncio.run(exercise())


def read_with_base(base_python: str, database: Path) -> dict:
    version = run(
        [
            base_python,
            "-c",
            "import importlib.metadata as m; print(m.version('beaver-db'))",
        ]
    )
    if version.returncode != 0 or version.stdout.strip() != VERSION:
        fail(f"base interpreter holds {version.stdout.strip()!r}, expected {VERSION}")
    probe = (
        "import json, sys\n"
        "from beaver import BeaverDB\n"
        "with BeaverDB(sys.argv[1]) as db:\n"
        "    print(json.dumps(db.dict('clean-install').get('answer')))\n"
    )
    result = run([base_python, "-c", probe, str(database)])
    if result.returncode != 0:
        fail(f"the base interpreter could not read {database}:\n{result.stderr}")
    return json.loads(result.stdout)


def serve_with_python(database: Path, port: int, directory: Path):
    script = directory / "server.py"
    script.write_text(SERVER_SCRIPT)
    log = directory / "server.log"
    stream = log.open("wb")
    process = subprocess.Popen(
        [sys.executable, str(script), str(database), str(port), API_KEY],
        stdout=stream,
        stderr=subprocess.STDOUT,
        env=clean_env(),
        cwd="/tmp",
    )
    return process, log, stream


def serve_with_cli(database: Path, port: int, directory: Path):
    log = directory / "server.log"
    stream = log.open("wb")
    process = subprocess.Popen(
        [
            str(console_script()),
            "serve",
            "--db",
            str(database),
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
            "--api-key",
            API_KEY,
        ],
        stdout=stream,
        stderr=subprocess.STDOUT,
        env=clean_env(),
        cwd="/tmp",
    )
    return process, log, stream


def stop(process: subprocess.Popen, stream) -> None:
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=15)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=15)
    stream.close()


def server_lane(mode: str, base_python: str | None) -> dict:
    import fastapi  # noqa: F401
    import httpx  # noqa: F401
    import uvicorn  # noqa: F401

    if mode == "remote" and has_module(sys.executable, "typer"):
        fail("the remote extra must not install typer")
    if base_python is None:
        fail("--base-python is required for the independent-persistence check")

    with tempfile.TemporaryDirectory(prefix="rc-remote-") as temporary:
        directory = Path(temporary)
        database = directory / "service.db"
        port = free_port()
        url = f"http://127.0.0.1:{port}/openapi.json"
        if mode == "cli-remote":
            process, log, stream = serve_with_cli(database, port, directory)
        else:
            process, log, stream = serve_with_python(database, port, directory)
        try:
            wait_for_openapi(url, process, log)

            status, body = http_status(url, API_KEY)
            if status != 200:
                fail(f"authenticated /openapi.json returned {status}: {body[:200]!r}")
            schema = json.loads(body)
            if schema.get("info", {}).get("title") != "beaver":
                fail(f"unexpected OpenAPI title: {schema.get('info')}")
            if schema.get("info", {}).get("version") != VERSION:
                fail(f"unexpected OpenAPI version: {schema.get('info')}")
            if not schema.get("paths"):
                fail("OpenAPI document has no paths")

            status, _ = http_status(url, None)
            if status != 401:
                fail(f"unauthenticated /openapi.json returned {status}, expected 401")
            status, _ = http_status(url, WRONG_KEY)
            if status != 401:
                fail(
                    f"/openapi.json with a wrong token returned {status}, expected 401"
                )

            write_and_read(url.replace("/openapi.json", ""))
        finally:
            stop(process, stream)

        stored = read_with_base(base_python, database)
        if stored != {"n": 42, "mode": "authenticated"}:
            fail(f"the base interpreter read {stored!r} after the server wrote")

        return {
            "openapi": "200 authenticated, 401 missing and wrong token",
            "authenticated_roundtrip": "set and get through the installed client",
            "independent_persistence": f"base interpreter read {stored}",
            "server_start": (
                "beaver serve" if mode == "cli-remote" else "create_app + uvicorn"
            ),
        }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=MODES, required=True)
    parser.add_argument("--wheel", type=Path, required=True)
    parser.add_argument("--base-python", default=None)
    args = parser.parse_args()

    evidence: dict[str, object] = {
        "mode": args.mode,
        "versions": installed_versions(),
        "identity": check_identity(args.wheel),
    }

    if args.mode == "base":
        for module in ("typer", "fastapi", "uvicorn", "httpx"):
            if has_module(sys.executable, module):
                fail(f"the base wheel must not install {module}")
        script = console_script()
        result = run([str(script), "--version"])
        if result.returncode == 0:
            fail("the console script must fail without the cli extra")
        if "typer" not in result.stderr:
            fail(f"the base console script did not name typer: {result.stderr!r}")
        evidence["console_script"] = "exits 1 with No module named 'typer'"

    elif args.mode == "cli":
        if not has_module(sys.executable, "typer"):
            fail("the cli extra did not install typer")
        for module in ("fastapi", "uvicorn", "httpx"):
            if has_module(sys.executable, module):
                fail(f"the cli extra must not install {module}")
        script = console_script()
        version = run([str(script), "--version"])
        if version.returncode != 0 or version.stdout.strip() != f"beaver {VERSION}":
            fail(f"beaver --version failed: {version.stdout!r} {version.stderr!r}")
        with tempfile.TemporaryDirectory(prefix="rc-cli-") as temporary:
            database = Path(temporary) / "local.db"
            write = run(
                [str(script), "--db", str(database), "dict", "d", "set", "k", "1"]
            )
            if write.returncode != 0:
                fail(f"local write failed: {write.stderr}")
            read = run([str(script), "--db", str(database), "dict", "d", "get", "k"])
            if read.returncode != 0 or read.stdout.strip() in ("", "null"):
                fail(f"local read failed: {read.stdout!r} {read.stderr!r}")
            remote = run(
                [
                    str(script),
                    "--url",
                    "http://127.0.0.1:1",
                    "--api-key",
                    "x",
                    "dict",
                    "d",
                    "count",
                ]
            )
            if remote.returncode == 0:
                fail("--url must refuse without the remote extra")
            if "httpx" not in remote.stderr and "remote extra" not in remote.stderr:
                fail(f"--url did not name httpx or the remote extra: {remote.stderr!r}")
            serve = run([str(script), "serve", "--db", str(database)])
            if serve.returncode == 0:
                fail("serve must refuse without the remote extra")
            if "remote extra" not in serve.stderr:
                fail(f"serve did not name the remote extra: {serve.stderr!r}")
        evidence["commands"] = "local commands work; --url and serve refuse on remote"

    else:
        evidence["server"] = server_lane(args.mode, args.base_python)

    if evidence["versions"].get("typer") is None:
        evidence["versions"].pop("typer", None)
    print(json.dumps(evidence, indent=2, default=str))


if __name__ == "__main__":
    main()
