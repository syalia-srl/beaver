import json
import pytest
from typer.testing import CliRunner

from beaver.cli.main import app


runner = CliRunner()


def test_cli_local_set_then_get(tmp_path):
    db_path = str(tmp_path / "x.db")
    result = runner.invoke(
        app, ["--db", db_path, "dict", "u", "set", "alice", '{"name":"Alice"}']
    )
    assert result.exit_code == 0, result.output

    result = runner.invoke(app, ["--db", db_path, "dict", "u", "get", "alice"])
    assert result.exit_code == 0, result.output
    assert json.loads(result.output) == {"name": "Alice"}


def test_cli_count_and_clear(tmp_path):
    db_path = str(tmp_path / "x.db")
    runner.invoke(app, ["--db", db_path, "dict", "u", "set", "a", '{"v":1}'])
    runner.invoke(app, ["--db", db_path, "dict", "u", "set", "b", '{"v":2}'])

    result = runner.invoke(app, ["--db", db_path, "dict", "u", "count"])
    assert result.exit_code == 0
    assert json.loads(result.output) == 2

    result = runner.invoke(app, ["--db", db_path, "dict", "u", "clear"])
    assert result.exit_code == 0

    result = runner.invoke(app, ["--db", db_path, "dict", "u", "count"])
    assert json.loads(result.output) == 0


def test_cli_get_missing_exits_nonzero(tmp_path):
    db_path = str(tmp_path / "x.db")
    result = runner.invoke(app, ["--db", db_path, "dict", "u", "get", "missing"])
    assert result.exit_code != 0


def test_cli_requires_exactly_one_source(tmp_path):
    db_path = str(tmp_path / "x.db")
    result = runner.invoke(app, ["dict", "u", "count"])
    assert result.exit_code != 0
    assert "exactly one" in result.output.lower() or "db" in result.output.lower()


def test_cli_set_value_from_stdin(tmp_path):
    db_path = str(tmp_path / "x.db")
    result = runner.invoke(
        app,
        ["--db", db_path, "dict", "u", "set", "alice", "-"],
        input='{"name":"Alice","src":"stdin"}',
    )
    assert result.exit_code == 0, result.output

    result = runner.invoke(app, ["--db", db_path, "dict", "u", "get", "alice"])
    assert json.loads(result.output) == {"name": "Alice", "src": "stdin"}


@pytest.fixture
def remote_server(tmp_path, monkeypatch):
    """Stand up an ASGI app and monkeypatch httpx.AsyncClient to use it."""
    import asyncio

    import httpx
    from httpx import ASGITransport

    from beaver.core import AsyncBeaverDB
    from beaver.server import create_app

    async def boot():
        adb = AsyncBeaverDB(str(tmp_path / "remote.db"))
        await adb.connect()
        return adb

    loop = asyncio.new_event_loop()
    adb = loop.run_until_complete(boot())
    fastapi_app = create_app(adb)
    transport = ASGITransport(app=fastapi_app)

    original_init = httpx.AsyncClient.__init__

    def patched_init(self, *args, **kwargs):
        kwargs.pop("transport", None)
        original_init(self, *args, transport=transport, **kwargs)

    monkeypatch.setattr(httpx.AsyncClient, "__init__", patched_init)
    try:
        yield
    finally:
        # Close the DB (and its aiosqlite thread) so the test process can exit.
        loop.run_until_complete(adb.close())
        loop.close()


def test_cli_remote_set_then_get(remote_server):
    result = runner.invoke(
        app, ["--url", "http://test", "dict", "u", "set", "alice", '{"name":"Alice"}']
    )
    assert result.exit_code == 0, result.output

    result = runner.invoke(app, ["--url", "http://test", "dict", "u", "get", "alice"])
    assert result.exit_code == 0, result.output
    assert json.loads(result.output) == {"name": "Alice"}


# --- list CLI ---


def test_cli_list_push_count_get(tmp_path):
    db_path = str(tmp_path / "x.db")
    runner.invoke(app, ["--db", db_path, "list", "items", "push", '{"v":1}'])
    runner.invoke(app, ["--db", db_path, "list", "items", "push", '{"v":2}'])
    result = runner.invoke(app, ["--db", db_path, "list", "items", "count"])
    assert json.loads(result.output) == 2
    result = runner.invoke(app, ["--db", db_path, "list", "items", "get", "0"])
    assert json.loads(result.output) == {"v": 1}


def test_cli_list_insert_then_get(tmp_path):
    db_path = str(tmp_path / "x.db")
    runner.invoke(app, ["--db", db_path, "list", "items", "push", '{"v":1}'])
    runner.invoke(app, ["--db", db_path, "list", "items", "push", '{"v":3}'])
    runner.invoke(app, ["--db", db_path, "list", "items", "insert", "1", '{"v":2}'])
    result = runner.invoke(app, ["--db", db_path, "list", "items", "get", "1"])
    assert json.loads(result.output) == {"v": 2}


def test_cli_list_pop(tmp_path):
    db_path = str(tmp_path / "x.db")
    runner.invoke(app, ["--db", db_path, "list", "items", "push", '{"v":1}'])
    runner.invoke(app, ["--db", db_path, "list", "items", "push", '{"v":2}'])
    result = runner.invoke(app, ["--db", db_path, "list", "items", "pop"])
    assert json.loads(result.output) == {"v": 2}


def test_cli_list_remote(remote_server):
    result = runner.invoke(
        app, ["--url", "http://test", "list", "items", "push", '{"v":1}']
    )
    assert result.exit_code == 0, result.output
    result = runner.invoke(app, ["--url", "http://test", "list", "items", "count"])
    assert json.loads(result.output) == 1


# --- queue CLI ---


def test_cli_queue_put_then_get(tmp_path):
    db_path = str(tmp_path / "x.db")
    runner.invoke(
        app,
        ["--db", db_path, "queue", "jobs", "put", '{"task":"a"}', "--priority", "1"],
    )
    result = runner.invoke(app, ["--db", db_path, "queue", "jobs", "count"])
    assert json.loads(result.output) == 1
    result = runner.invoke(app, ["--db", db_path, "queue", "jobs", "get", "--no-block"])
    assert json.loads(result.output)["data"] == {"task": "a"}


def test_cli_queue_peek_empty(tmp_path):
    db_path = str(tmp_path / "x.db")
    result = runner.invoke(app, ["--db", db_path, "queue", "jobs", "peek"])
    assert result.exit_code == 0
    assert result.output.strip() == ""  # None → no print


# --- log CLI ---


def test_cli_log_then_count_and_range(tmp_path):
    db_path = str(tmp_path / "x.db")
    runner.invoke(
        app,
        ["--db", db_path, "log", "events", "log", '{"e":"a"}', "--timestamp", "100"],
    )
    runner.invoke(
        app,
        ["--db", db_path, "log", "events", "log", '{"e":"b"}', "--timestamp", "200"],
    )
    result = runner.invoke(app, ["--db", db_path, "log", "events", "count"])
    assert json.loads(result.output) == 2

    result = runner.invoke(app, ["--db", db_path, "log", "events", "range"])
    entries = json.loads(result.output)
    assert len(entries) == 2
    assert entries[0]["data"] == {"e": "a"}
    assert entries[0]["timestamp"] == 100.0


def test_cli_log_range_with_bounds(tmp_path):
    db_path = str(tmp_path / "x.db")
    for i, ts in enumerate([100, 200, 300]):
        runner.invoke(
            app,
            [
                "--db",
                db_path,
                "log",
                "events",
                "log",
                f'{{"i":{i}}}',
                "--timestamp",
                str(ts),
            ],
        )
    result = runner.invoke(
        app,
        [
            "--db",
            db_path,
            "log",
            "events",
            "range",
            "--start",
            "150",
            "--end",
            "250",
        ],
    )
    entries = json.loads(result.output)
    assert len(entries) == 1
    assert entries[0]["data"] == {"i": 1}


def test_cli_log_remote(remote_server):
    result = runner.invoke(
        app,
        [
            "--url",
            "http://test",
            "log",
            "events",
            "log",
            '{"e":"a"}',
            "--timestamp",
            "100",
        ],
    )
    assert result.exit_code == 0, result.output
    result = runner.invoke(app, ["--url", "http://test", "log", "events", "count"])
    assert json.loads(result.output) == 1


def test_cli_sketch_add_count_and_contains(tmp_path):
    db_path = str(tmp_path / "sketch.db")
    base = [
        "--db",
        db_path,
        "sketch",
        "--capacity",
        "10000",
        "--error-rate",
        "0.02",
        "seen",
    ]

    result = runner.invoke(app, base + ["add", '"a"'])
    assert result.exit_code == 0, result.output

    result = runner.invoke(app, base + ["count"])
    assert result.exit_code == 0, result.output
    assert json.loads(result.output) == 1

    result = runner.invoke(app, base + ["contains", '"a"'])
    assert result.exit_code == 0, result.output
    assert json.loads(result.output) is True

    result = runner.invoke(app, base + ["clear"])
    assert result.exit_code == 0, result.output

    result = runner.invoke(app, base + ["count"])
    assert json.loads(result.output) == 0
