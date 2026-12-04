"""Installed-wheel CLI acceptance: local file, real loopback server, 2.5 oracle.

Run this with the interpreter that installed the candidate wheel::

    "$VENV/bin/python" -m pytest tests/test_python_cli.py

Every call is a fresh subprocess against ``$VENV/bin/beaver``, never an
in-process Typer runner, and the subprocesses run outside the checkout with a
clean environment. The remote lanes start ``beaver serve`` as a real uvicorn
process on a loopback socket with bearer auth, so the test crosses the wire as
a user does.

Optional lanes, each skipped when its interpreter is not supplied:

``BEAVER_25_PYTHON``
    An interpreter whose ``beaver-db`` is exactly 2.5.0. The candidate's
    dict/list/queue/log grammar and runtime JSON are compared with it.
``BEAVER_BASE_PYTHON``
    An interpreter with the candidate wheel and no extras. The console script
    must fail because ``typer`` belongs to the ``cli`` extra.
``BEAVER_CLI_ONLY_PYTHON``
    An interpreter with ``beaver-db[cli]`` and no ``remote`` extra. Local
    commands work; remote commands and ``serve`` refuse before opening a
    database.
"""

from __future__ import annotations

import json
import os
import re
import socket
import subprocess
import sys
import time
from pathlib import Path

import pytest

import beaver
from beaver.api import (
    BLOB_LOCAL_ONLY,
    BLOB_OPERATIONS,
    DICT_OPERATIONS,
    DOCS_LOCAL_ONLY,
    DOCS_OPERATIONS,
    LIST_OPERATIONS,
    LOG_OPERATIONS,
    QUEUE_OPERATIONS,
    SKETCH_OPERATIONS,
    VECTOR_OPERATIONS,
)

VERSION = "3.0.0rc1"
API_KEY = "cli-acceptance-key"
CHECKOUT = Path(__file__).resolve().parents[3]
CLI = Path(os.environ.get("BEAVER_CLI") or (Path(sys.executable).parent / "beaver"))

FAMILIES = {
    "dict": DICT_OPERATIONS,
    "list": LIST_OPERATIONS,
    "queue": QUEUE_OPERATIONS,
    "log": LOG_OPERATIONS,
    "sketch": SKETCH_OPERATIONS,
    "blob": BLOB_OPERATIONS,
    "docs": DOCS_OPERATIONS,
    "vectors": VECTOR_OPERATIONS,
}
LOCAL_ONLY = {"blob": BLOB_LOCAL_ONLY, "docs": DOCS_LOCAL_ONLY}
# The two local-only families have a file-level CLI shape for dump/load only;
# `batched` is declared local-only but has no command.
CLI_LOCAL_ONLY = {
    family: {name for name in declared if name in {"dump", "load"}}
    for family, declared in LOCAL_ONLY.items()
}


# --- process helpers ------------------------------------------------------


def clean_env(**extra: str) -> dict[str, str]:
    """An environment that cannot put the checkout on the subprocess path."""
    env = {
        key: value
        for key, value in os.environ.items()
        if key not in ("PYTHONPATH", "PYTHONHOME", "PYTHONSTARTUP")
    }
    env.update(
        {
            "NO_COLOR": "1",
            "TERM": "dumb",
            "COLUMNS": "200",
            "PYTHONIOENCODING": "utf-8",
        }
    )
    env.update(extra)
    return env


def run_cli(
    *args: object,
    input: str | None = None,
    env: dict[str, str] | None = None,
    timeout: float = 60,
    cwd: str | None = None,
) -> subprocess.CompletedProcess[str]:
    result = subprocess.run(
        [str(CLI), *(str(arg) for arg in args)],
        input=input,
        text=True,
        capture_output=True,
        env=env or clean_env(),
        cwd=cwd or "/tmp",
        timeout=timeout,
    )
    return result


def ok(*args: object, **kwargs) -> subprocess.CompletedProcess[str]:
    result = run_cli(*args, **kwargs)
    assert result.returncode == 0, (
        f"beaver {' '.join(map(str, args))} exited {result.returncode}\n"
        f"stdout:\n{result.stdout}\nstderr:\n{result.stderr}"
    )
    return result


def emitted(*args: object, **kwargs):
    """Run a command and decode its JSON stdout, as a caller would."""
    result = ok(*args, **kwargs)
    return json.loads(result.stdout) if result.stdout.strip() else None


def run_python(interpreter: str, code: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [interpreter, "-I", "-c", code],
        text=True,
        capture_output=True,
        env=clean_env(),
        cwd="/tmp",
        timeout=60,
    )


def installed_version(interpreter: str) -> str | None:
    result = run_python(interpreter, "import beaver; print(beaver.__version__)")
    return result.stdout.strip() if result.returncode == 0 else None


def script_for(interpreter: str) -> Path:
    return Path(interpreter).parent / "beaver"


# --- fixtures -------------------------------------------------------------


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


class Loopback:
    """A real ``beaver serve`` process and the file it owns."""

    def __init__(self, directory: Path):
        self.directory = directory
        self.db = directory / "server.db"
        self.log = directory / "server.log"
        self.port = free_port()
        self.url = f"http://127.0.0.1:{self.port}"
        self.process: subprocess.Popen | None = None

    def start(self):
        stream = self.log.open("wb")
        self._stream = stream
        self.process = subprocess.Popen(
            [
                str(CLI),
                "serve",
                "--db",
                str(self.db),
                "--host",
                "127.0.0.1",
                "--port",
                str(self.port),
                "--api-key",
                API_KEY,
            ],
            stdout=stream,
            stderr=subprocess.STDOUT,
            env=clean_env(),
            cwd=str(self.directory),
        )
        deadline = time.monotonic() + 40
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise AssertionError(self.output())
            probe = run_cli(
                "--url",
                self.url,
                "--api-key",
                API_KEY,
                "dict",
                "readiness",
                "count",
                timeout=10,
            )
            if probe.returncode == 0:
                return self
            time.sleep(0.1)
        self.stop()
        raise AssertionError(
            f"beaver serve did not answer at {self.url}\n{self.output()}"
        )

    def output(self) -> str:
        self._stream.flush()
        return self.log.read_text(errors="replace")

    def stop(self):
        if self.process is not None and self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=10)
        self._stream.close()


@pytest.fixture(scope="module")
def server(tmp_path_factory):
    directory = tmp_path_factory.mktemp("cli-server")
    loopback = Loopback(directory).start()
    try:
        yield loopback
    finally:
        loopback.stop()


# --- installed identity, packaging and help -------------------------------


def test_console_script_is_the_installed_wheel():
    assert CLI.is_file(), CLI
    resolved = CLI.resolve()
    assert not resolved.is_relative_to(CHECKOUT), resolved
    assert str(resolved).startswith(str(Path(sys.prefix).resolve())), resolved

    package = Path(beaver.__file__).resolve()
    assert package.is_relative_to(Path(sys.prefix).resolve()), package
    assert "site-packages" in package.parts, package
    assert "spike/dict/python" not in str(package), package

    import importlib.metadata

    distribution = importlib.metadata.distribution("beaver-db")
    assert distribution.version == VERSION, distribution.version
    assert beaver.__version__ == VERSION, beaver.__version__

    shebang = CLI.read_text().splitlines()[0]
    assert shebang.startswith("#!"), shebang
    assert str(Path(sys.prefix).resolve()) in shebang, shebang

    assert ok("--version").stdout.strip() == f"beaver {VERSION}"


def test_wheel_metadata_declares_the_extras():
    import importlib.metadata

    metadata = importlib.metadata.metadata("beaver-db")
    extras = set(metadata.get_all("Provides-Extra") or [])
    assert {"cli", "remote", "security"} <= extras, extras

    requirements = metadata.get_all("Requires-Dist") or []
    base = [row for row in requirements if "extra ==" not in row]
    assert [row for row in base if not row.startswith("pydantic")] == [], base
    assert len(base) == 1, base

    typer = [row for row in requirements if row.startswith("typer")]
    assert typer and all(
        re.search(r"extra\s*==\s*['\"]cli['\"]", row) for row in typer
    ), typer

    def named(name: str) -> list[str]:
        pattern = re.compile(rf"^{re.escape(name)}(?![A-Za-z0-9_.-])")
        return [row for row in requirements if pattern.match(row)]

    for dependency in ("fastapi", "uvicorn", "httpx", "opentelemetry-api"):
        rows = named(dependency)
        assert rows and all(
            re.search(r"extra\s*==\s*['\"]remote['\"]", row) for row in rows
        ), rows
        assert all("standard" not in row for row in rows), rows

    # The server needs FastAPI, uvicorn and httpx only. fastapi[standard]
    # would add fastapi-cli, the OpenTelemetry SDK/exporters and web helpers.
    inherited = [
        row
        for row in requirements
        if row.startswith(
            ("fastapi-cli", "opentelemetry-sdk", "opentelemetry-exporter")
        )
    ]
    assert inherited == [], inherited

    # The upper bound excludes the opentelemetry-api release that made
    # get_logger() keyword-only while FastAPI still calls it positionally.
    otel = named("opentelemetry-api")
    assert otel and any("<1.46" in row for row in otel), otel

    entry_points = importlib.metadata.entry_points(group="console_scripts")
    installed = [point for point in entry_points if point.name == "beaver"]
    assert len(installed) == 1, installed
    assert installed[0].value == "beaver.cli.main:app", installed[0].value


def test_help_without_a_database_or_server():
    root = ok("--help")
    assert "Usage: beaver" in root.stdout
    for name in (*FAMILIES, "serve", "migrate"):
        assert name in root.stdout, name
    for option in ("--db", "--url", "--api-key", "--raw", "--version"):
        assert option in root.stdout, option


@pytest.mark.parametrize("family", sorted(FAMILIES))
def test_group_help_lists_the_registry(family):
    result = ok(family, "--help")
    expected = {operation.name for operation in FAMILIES[family]}
    expected |= CLI_LOCAL_ONLY.get(family, set())
    for name in expected:
        assert name in result.stdout, (family, name, result.stdout)


@pytest.mark.parametrize(
    ("family", "command"),
    [
        (family, name)
        for family, operations in FAMILIES.items()
        for name in [
            *(operation.name for operation in operations),
            *CLI_LOCAL_ONLY.get(family, set()),
        ]
    ],
)
def test_every_command_help_is_reachable(family, command):
    result = ok(family, "probe", command, "--help")
    assert "Usage:" in result.stdout


def test_dump_help_matches_the_family():
    blob = ok("blob", "probe", "dump", "--help")
    docs = ok("docs", "probe", "dump", "--help")
    assert "--payload" in blob.stdout
    assert "--payload" not in docs.stdout


def test_root_requires_exactly_one_source():
    neither = run_cli("dict", "probe", "count")
    assert neither.returncode != 0
    assert "one of --db or --url" in neither.stderr

    both = run_cli(
        "--db", "/tmp/a.db", "--url", "http://127.0.0.1:1", "dict", "x", "count"
    )
    assert both.returncode != 0
    assert "one of --db or --url" in both.stderr


# --- local file -----------------------------------------------------------


def test_local_dict_and_list(tmp_path):
    db = tmp_path / "local.db"
    root = ("--db", str(db))

    ok(*root, "dict", "settings", "set", "theme", '"dark"')
    assert emitted(*root, "dict", "settings", "get", "theme") == "dark"
    raw = ok(*root, "--raw", "dict", "settings", "get", "theme")
    assert raw.stdout.strip() == '"dark"'
    stdin = ok(
        *root,
        "dict",
        "settings",
        "set",
        "config",
        "-",
        input='{"nested":[1,2]}',
    )
    assert stdin.stdout == ""
    assert emitted(*root, "dict", "settings", "get", "config") == {"nested": [1, 2]}
    assert emitted(*root, "dict", "settings", "contains", "theme") is True
    assert emitted(*root, "dict", "settings", "count") == 2
    assert emitted(*root, "dict", "settings", "fetch", "missing") is None
    assert emitted(*root, "dict", "settings", "pop", "theme") == "dark"
    assert emitted(*root, "dict", "settings", "delete", "config") is None
    assert emitted(*root, "dict", "settings", "count") == 0

    ok(*root, "list", "items", "push", "1")
    ok(*root, "list", "items", "push", '"two"')
    ok(*root, "list", "items", "prepend", "0")
    assert emitted(*root, "list", "items", "get", "1") == 1
    ok(*root, "list", "items", "set", "1", "9")
    ok(*root, "list", "items", "insert", "2", "8")
    assert emitted(*root, "list", "items", "count") == 4
    assert emitted(*root, "list", "items", "contains", "9") is True
    assert emitted(*root, "list", "items", "deque") == 0
    assert emitted(*root, "list", "items", "pop") == "two"
    assert emitted(*root, "list", "items", "delete", "0") is None
    assert emitted(*root, "list", "items", "count") == 1

    bad = run_cli(*root, "dict", "settings", "set", "broken", "{")
    assert bad.returncode != 0
    assert "invalid JSON" in bad.stderr


def test_local_queue_log_and_sketch(tmp_path):
    db = tmp_path / "local.db"
    root = ("--db", str(db))

    ok(*root, "queue", "jobs", "put", '"low"', "--priority", "5")
    ok(*root, "queue", "jobs", "put", '"high"', "--priority", "1")
    assert emitted(*root, "queue", "jobs", "peek")["data"] == "high"
    first = emitted(*root, "queue", "jobs", "get", "--no-block")
    assert first["data"] == "high" and first["priority"] == 1.0
    second = emitted(*root, "queue", "jobs", "get", "--no-block")
    assert second["data"] == "low" and second["priority"] == 5.0
    assert emitted(*root, "queue", "jobs", "count") == 0
    empty = run_cli(*root, "queue", "jobs", "get", "--no-block")
    assert empty.returncode != 0
    assert "IndexError" in empty.stderr or "empty" in empty.stderr.lower()

    ok(*root, "log", "events", "log", '{"m":1}', "--timestamp", "100")
    ok(*root, "log", "events", "log", '{"m":2}', "--timestamp", "101")
    assert emitted(
        *root, "log", "events", "range", "--start", "99", "--end", "102"
    ) == [
        {"timestamp": 100.0, "data": {"m": 1}},
        {"timestamp": 101.0, "data": {"m": 2}},
    ]
    assert emitted(
        *root, "log", "events", "range", "--start", "99", "--limit", "1"
    ) == [{"timestamp": 100.0, "data": {"m": 1}}]
    assert emitted(*root, "log", "events", "count") == 2
    assert isinstance(emitted(*root, "log", "events", "indexes"), (list, dict))

    ok(
        *root,
        "sketch",
        "--capacity",
        "1000",
        "--error-rate",
        "0.01",
        "seen",
        "add",
        '"apple"',
    )
    assert emitted(*root, "sketch", "seen", "contains", '"apple"') is True
    assert emitted(*root, "sketch", "seen", "count") == 1
    ok(*root, "sketch", "seen", "clear")
    assert emitted(*root, "sketch", "seen", "count") == 0


def test_local_c14_binary_documents_and_vectors(tmp_path):
    db = tmp_path / "local.db"
    raw = bytes(range(256)) + b"\x00\xffnot-utf8"
    source = tmp_path / "source.bin"
    source.write_bytes(raw)
    output = tmp_path / "output.bin"
    root = ("--db", str(db))

    ok(
        *root,
        "blob",
        "assets",
        "put",
        "logo",
        "--file",
        str(source),
        "--metadata",
        '{"kind":"bin"}',
    )
    ok(*root, "blob", "assets", "get", "logo", "--output", str(output))
    assert output.read_bytes() == raw

    encoded = emitted(*root, "blob", "assets", "get", "logo")
    assert isinstance(encoded, str)
    import base64

    assert base64.b64decode(encoded) == raw
    fetched = emitted(*root, "blob", "assets", "fetch", "logo")
    assert fetched["key"] == "logo" and fetched["metadata"] == {"kind": "bin"}
    assert base64.b64decode(fetched["data"]) == raw
    assert emitted(*root, "blob", "assets", "keys") == ["logo"]
    assert emitted(*root, "blob", "assets", "count") == 1

    ok(*root, "blob", "assets", "put", "copy", '{"base64": "AAH/"}')
    assert emitted(*root, "blob", "assets", "get", "copy") == "AAH/"

    ok(
        *root,
        "docs",
        "pages",
        "index",
        "--id",
        "alpha",
        '{"title":"Alpha","kind":"a","rank":1}',
    )
    ok(
        *root,
        "docs",
        "pages",
        "index",
        "--id",
        "beta",
        '{"title":"Beta","kind":"b","rank":2}',
    )
    ok(
        *root,
        "docs",
        "pages",
        "index",
        "--id",
        "gamma",
        '{"title":"Gamma","kind":"a","rank":3}',
    )
    assert emitted(*root, "docs", "pages", "get", "alpha") == {
        "id": "alpha",
        "body": {"title": "Alpha", "kind": "a", "rank": 1},
    }
    many = emitted(*root, "docs", "pages", "get_many", '["alpha","gamma"]')
    assert [row["id"] for row in many] == ["alpha", "gamma"]
    first = emitted(
        *root, "docs", "pages", "search", "Alpha", "--limit", "1", "--offset", "0"
    )
    assert len(first) == 1 and first[0]["document"]["id"] == "alpha"
    filtered = emitted(
        *root,
        "docs",
        "pages",
        "search",
        "--where",
        '[{"path":"kind","operator":"==","value":"a"}]',
        "--sort",
        '{"rank":"desc"}',
    )
    assert [row["document"]["id"] for row in filtered] == ["gamma", "alpha"]
    assert emitted(*root, "docs", "pages", "count") == 3

    ok(
        *root,
        "vectors",
        "--dim",
        "4",
        "--metric",
        "l2",
        "emb",
        "set",
        "a",
        "[1,0,0,0]",
        "--metadata",
        '{"tag":"a"}',
    )
    ok(*root, "vectors", "emb", "set", "b", "[0.9,0.1,0,0]")
    stored = emitted(*root, "vectors", "emb", "get", "a")
    assert stored["vector"] == [1.0, 0.0, 0.0, 0.0]
    assert stored["metadata"] == {"tag": "a"}
    near = emitted(*root, "vectors", "emb", "near", "[1,0,0,0]", "--k", "2")
    assert [hit["id"] for hit in near["hits"]][:2] == ["a", "b"]
    assert near["hits"][0]["distance"] == 0.0
    assert emitted(*root, "vectors", "emb", "count") == 2
    ok(*root, "vectors", "emb", "delete", "b")
    assert emitted(*root, "vectors", "emb", "count") == 1

    # The file remains a plain SQLite database, with only dunder tables.
    import sqlite3

    with sqlite3.connect(db) as connection:
        assert connection.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
        names = [
            row[0]
            for row in connection.execute(
                "SELECT name FROM sqlite_schema WHERE type='table'"
            )
        ]
        assert names and all(
            name.startswith("__beaver_") or name.startswith("sqlite_") for name in names
        ), names
        assert (
            connection.execute("SELECT COUNT(*) FROM __beaver_blobs__").fetchone()[0]
            == 2
        )
        assert (
            connection.execute("SELECT COUNT(*) FROM __beaver_documents__").fetchone()[
                0
            ]
            == 3
        )
        assert (
            connection.execute(
                "SELECT data FROM __beaver_blobs__ WHERE key='logo'"
            ).fetchone()[0]
            == raw
        )


def test_local_dump_and_load(tmp_path):
    source = tmp_path / "source.db"
    target = tmp_path / "target.db"
    blob_dump = tmp_path / "blobs.json"
    docs_dump = tmp_path / "docs.json"

    ok("--db", str(source), "blob", "assets", "put", "logo", '"hello"')
    ok("--db", str(source), "docs", "pages", "index", "--id", "a", '{"t":"A"}')
    ok(
        "--db",
        str(source),
        "blob",
        "assets",
        "dump",
        "--payload",
        "--output",
        str(blob_dump),
    )
    ok("--db", str(source), "docs", "pages", "dump", "--output", str(docs_dump))
    assert json.loads(blob_dump.read_text())["metadata"]["count"] == 1
    assert json.loads(docs_dump.read_text())["metadata"]["count"] == 1

    ok("--db", str(target), "blob", "assets", "load", "--file", str(blob_dump))
    ok("--db", str(target), "docs", "pages", "load", "--file", str(docs_dump))
    assert emitted("--db", str(target), "blob", "assets", "get", "logo") == "aGVsbG8="
    assert emitted("--db", str(target), "docs", "pages", "get", "a")["body"] == {
        "t": "A"
    }


# --- remote server --------------------------------------------------------


def remote(server: Loopback, *args: object, **kwargs):
    return run_cli("--url", server.url, "--api-key", API_KEY, *args, **kwargs)


def test_remote_roundtrip(server):
    ok_remote = lambda *args, **kwargs: remote(server, *args, **kwargs)
    assert ok_remote("dict", "rd", "set", "theme", '"dark"').returncode == 0
    assert (
        emitted("--url", server.url, "--api-key", API_KEY, "dict", "rd", "get", "theme")
        == "dark"
    )
    ok_remote("dict", "rd", "delete", "theme")
    assert (
        emitted("--url", server.url, "--api-key", API_KEY, "dict", "rd", "count") == 0
    )

    ok_remote("list", "rl", "push", "1")
    ok_remote("list", "rl", "push", '"two"')
    assert (
        emitted("--url", server.url, "--api-key", API_KEY, "list", "rl", "get", "1")
        == "two"
    )

    ok_remote("queue", "rq", "put", '"x"', "--priority", "1")
    got = emitted(
        "--url", server.url, "--api-key", API_KEY, "queue", "rq", "get", "--no-block"
    )
    assert got["data"] == "x" and got["priority"] == 1.0

    ok_remote("log", "rg", "log", '{"m":1}', "--timestamp", "5")
    assert emitted(
        "--url", server.url, "--api-key", API_KEY, "log", "rg", "range", "--limit", "1"
    ) == [{"timestamp": 5.0, "data": {"m": 1}}]

    ok_remote("sketch", "--capacity", "100", "rs", "add", '"x"')
    assert (
        emitted(
            "--url", server.url, "--api-key", API_KEY, "sketch", "rs", "contains", '"x"'
        )
        is True
    )

    raw = bytes(range(256)) + b"\x00remote"
    source = server.directory / "remote.bin"
    output = server.directory / "remote-out.bin"
    source.write_bytes(raw)
    ok_remote("blob", "rb", "put", "k", "--file", str(source))
    ok_remote("blob", "rb", "get", "k", "--output", str(output))
    assert output.read_bytes() == raw
    import base64

    assert (
        base64.b64decode(
            emitted("--url", server.url, "--api-key", API_KEY, "blob", "rb", "get", "k")
        )
        == raw
    )

    ok_remote("docs", "rp", "index", "--id", "a", '{"t":"A"}')
    ok_remote("docs", "rp", "index", "--id", "b", '{"t":"B"}')
    page = emitted(
        "--url",
        server.url,
        "--api-key",
        API_KEY,
        "docs",
        "rp",
        "search",
        "--limit",
        "1",
        "--offset",
        "1",
    )
    assert len(page) == 1

    ok_remote("vectors", "--dim", "3", "rv", "set", "a", "[1,0,0]")
    near = emitted(
        "--url",
        server.url,
        "--api-key",
        API_KEY,
        "vectors",
        "rv",
        "near",
        "[1,0,0]",
        "--k",
        "1",
    )
    assert near["hits"][0]["id"] == "a"
    assert near["stats"]["visited"] >= 1


def test_remote_auth_and_refusals_leave_state(server):
    before = emitted("--url", server.url, "--api-key", API_KEY, "dict", "auth", "count")

    wrong = run_cli(
        "--url", server.url, "--api-key", "wrong", "dict", "auth", "set", "k", "1"
    )
    assert wrong.returncode != 0
    assert "bearer" in wrong.stderr.lower()
    missing = run_cli("--url", server.url, "dict", "auth", "set", "k", "1")
    assert missing.returncode != 0

    assert (
        emitted("--url", server.url, "--api-key", API_KEY, "dict", "auth", "count")
        == before
    )

    blob_before = emitted(
        "--url", server.url, "--api-key", API_KEY, "blob", "refuse", "count"
    )
    docs_before = emitted(
        "--url", server.url, "--api-key", API_KEY, "docs", "refuse", "count"
    )
    payload = server.directory / "refused.json"
    payload.write_text("{}")

    for family, command, extra in (
        ("blob", "dump", ("--output", str(server.directory / "refused-blob.json"))),
        ("blob", "load", ("--file", str(payload))),
        ("docs", "dump", ("--output", str(server.directory / "refused-docs.json"))),
        ("docs", "load", ("--file", str(payload))),
    ):
        result = remote(server, family, "refuse", command, *extra)
        assert result.returncode != 0, (family, command, result.stdout)
        assert "only available on local databases" in result.stderr, (
            family,
            command,
            result.stderr,
        )

    assert (
        emitted("--url", server.url, "--api-key", API_KEY, "blob", "refuse", "count")
        == blob_before
    )
    assert (
        emitted("--url", server.url, "--api-key", API_KEY, "docs", "refuse", "count")
        == docs_before
    )
    # A refused dump publishes nothing, not even an empty output file.
    assert not (server.directory / "refused-blob.json").exists()
    assert not (server.directory / "refused-docs.json").exists()


# --- 2.5 legacy grammar and runtime --------------------------------------

GRAMMAR = r"""
import json
from typer.main import get_command
from beaver.cli.main import app

root = get_command(app)


def param(item):
    return {
        "opts": sorted(getattr(item, "opts", None) or []),
        "required": bool(getattr(item, "required", False)),
        "nargs": getattr(item, "nargs", 1),
    }


def command(item):
    return [param(parameter) for parameter in item.params]


tree = {}
for name, item in root.commands.items():
    if hasattr(item, "commands"):
        tree[name] = {sub: command(cmd) for sub, cmd in item.commands.items()}
    else:
        tree[name] = command(item)
print(json.dumps(tree, sort_keys=True))
"""


def grammar(interpreter: str) -> dict:
    result = run_python(interpreter, GRAMMAR)
    assert result.returncode == 0, result.stderr
    return json.loads(result.stdout)


def signature(command: dict) -> tuple:
    options = sorted(tuple(row["opts"]) for row in command if row["opts"])
    arguments = sorted(
        (row["nargs"], row["required"]) for row in command if not row["opts"]
    )
    return options, arguments


def reference_python() -> str:
    interpreter = os.environ.get("BEAVER_25_PYTHON")
    if not interpreter:
        pytest.skip("BEAVER_25_PYTHON is not set")
    assert installed_version(interpreter) == "2.5.0", interpreter
    return interpreter


def test_legacy_grammar_matches_25():
    interpreter = reference_python()
    candidate = grammar(sys.executable)
    released = grammar(interpreter)

    assert set(released) <= set(candidate), (set(released), set(candidate))
    for family in ("dict", "list", "queue", "log"):
        assert set(candidate[family]) == set(released[family]), family
        for name in released[family]:
            assert signature(candidate[family][name]) == signature(
                released[family][name]
            ), (
                family,
                name,
                candidate[family][name],
                released[family][name],
            )

    # The sketch group landed on 2.5 main after the 2.5.0 release; the
    # candidate carries it and the four commands its registry declares.
    assert set(candidate["sketch"]) == {"add", "clear", "contains", "count"}


def test_legacy_runtime_output_matches_25(tmp_path):
    interpreter = reference_python()
    old_cli = script_for(interpreter)
    assert old_cli.is_file(), old_cli
    candidate_db = tmp_path / "candidate.db"
    released_db = tmp_path / "released.db"

    steps = [
        (["dict", "d", "set", "k", "1"], "exact"),
        (["dict", "d", "get", "k"], "exact"),
        (["dict", "d", "count"], "exact"),
        (["dict", "d", "contains", "k"], "exact"),
        (["dict", "d", "fetch", "missing"], "exact"),
        (["dict", "d", "fetch", "missing", "--default", "42"], "exact"),
        (["list", "l", "push", "1"], "exact"),
        (["list", "l", "push", '"two"'], "exact"),
        (["list", "l", "get", "1"], "exact"),
        (["list", "l", "count"], "exact"),
        (["list", "l", "pop"], "exact"),
        (["list", "l", "deque"], "exact"),
        (["log", "g", "log", '{"m":1}', "--timestamp", "100"], "exact"),
        (["log", "g", "log", '{"m":2}', "--timestamp", "101"], "exact"),
        (
            ["log", "g", "range", "--start", "99", "--end", "102", "--limit", "5"],
            "exact",
        ),
        (["log", "g", "count"], "exact"),
        (["queue", "q", "put", '"x"', "--priority", "3"], "exact"),
        (["queue", "q", "get", "--no-block"], "json-without-timestamp"),
    ]

    for args, mode in steps:
        new = subprocess.run(
            [str(CLI), "--db", str(candidate_db), *args],
            text=True,
            capture_output=True,
            env=clean_env(),
            cwd="/tmp",
            timeout=60,
        )
        old = subprocess.run(
            [str(old_cli), "--db", str(released_db), *args],
            text=True,
            capture_output=True,
            env=clean_env(),
            cwd="/tmp",
            timeout=60,
        )
        assert old.returncode == new.returncode == 0, (args, old.stderr, new.stderr)
        if mode == "exact":
            assert old.stdout == new.stdout, (args, old.stdout, new.stdout)
        else:
            old_row = json.loads(old.stdout)
            new_row = json.loads(new.stdout)
            old_row.pop("timestamp")
            new_row.pop("timestamp")
            assert old_row == new_row, (args, old_row, new_row)

    new_raw = ok("--db", str(candidate_db), "--raw", "dict", "d", "get", "k")
    old_raw = subprocess.run(
        [str(old_cli), "--db", str(released_db), "--raw", "dict", "d", "get", "k"],
        text=True,
        capture_output=True,
        env=clean_env(),
        cwd="/tmp",
        timeout=60,
    )
    assert old_raw.returncode == 0 and old_raw.stdout == new_raw.stdout


# --- optional dependencies ------------------------------------------------


def bare_python() -> str:
    interpreter = os.environ.get("BEAVER_BASE_PYTHON")
    if not interpreter:
        pytest.skip("BEAVER_BASE_PYTHON is not set")
    assert installed_version(interpreter) == VERSION, interpreter
    return interpreter


def test_base_wheel_requires_the_cli_extra():
    interpreter = bare_python()
    script = script_for(interpreter)
    assert script.is_file(), script
    for argument in ("--version", "--help"):
        result = subprocess.run(
            [str(script), argument],
            text=True,
            capture_output=True,
            env=clean_env(),
            cwd="/tmp",
            timeout=60,
        )
        assert result.returncode != 0
        assert "typer" in result.stderr, result.stderr
    probe = run_python(interpreter, "import typer")
    assert probe.returncode != 0
    probe = run_python(interpreter, "import fastapi")
    assert probe.returncode != 0


def test_cli_extra_without_remote_refuses_remote_and_serve(tmp_path):
    interpreter = os.environ.get("BEAVER_CLI_ONLY_PYTHON")
    if not interpreter:
        pytest.skip("BEAVER_CLI_ONLY_PYTHON is not set")
    assert installed_version(interpreter) == VERSION, interpreter
    script = script_for(interpreter)

    version = subprocess.run(
        [str(script), "--version"],
        text=True,
        capture_output=True,
        env=clean_env(),
        cwd="/tmp",
        timeout=60,
    )
    assert version.returncode == 0
    assert version.stdout.strip() == f"beaver {VERSION}"

    local = tmp_path / "cli-only.db"
    result = subprocess.run(
        [
            str(script),
            "--db",
            str(local),
            "dict",
            "d",
            "set",
            "k",
            "1",
        ],
        text=True,
        capture_output=True,
        env=clean_env(),
        cwd="/tmp",
        timeout=60,
    )
    assert result.returncode == 0, result.stderr

    remote = subprocess.run(
        [
            str(script),
            "--url",
            "http://127.0.0.1:1",
            "--api-key",
            "x",
            "dict",
            "d",
            "count",
        ],
        text=True,
        capture_output=True,
        env=clean_env(),
        cwd="/tmp",
        timeout=60,
    )
    assert remote.returncode != 0
    assert "httpx" in remote.stderr or "remote extra" in remote.stderr, remote.stderr

    serve = subprocess.run(
        [str(script), "serve", "--db", str(local)],
        text=True,
        capture_output=True,
        env=clean_env(),
        cwd="/tmp",
        timeout=60,
    )
    assert serve.returncode != 0
    assert "remote extra" in serve.stderr, serve.stderr


def test_checkout_is_not_on_the_import_path():
    # A subprocess that prints beaver.__file__ must name the wheel, not the
    # checkout that holds this test file.
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            "import beaver; print(beaver.__file__)",
        ],
        text=True,
        capture_output=True,
        env=clean_env(),
        cwd="/tmp",
        timeout=60,
    )
    assert result.returncode == 0, result.stderr
    assert "site-packages" in result.stdout
    assert str(CHECKOUT) not in result.stdout
    assert not Path(result.stdout.strip()).is_relative_to(CHECKOUT)
