"""Contract tests for the 3.0 remote collection slice.

These run against the wheel installed in the test interpreter. The server is a
real uvicorn process on a loopback socket, not an in-process ASGI transport, so
the evidence covers the wire as a caller reaches it.
"""

from __future__ import annotations

import asyncio
import hashlib
import io
import json
import os
import socket
import sqlite3
import subprocess
import threading
from pathlib import Path

import pytest
from pydantic import BaseModel

pytest.importorskip("fastapi")
httpx = pytest.importorskip("httpx")
uvicorn = pytest.importorskip("uvicorn")

from beaver import (
    AsyncBeaverDB,
    BeaverReadOnlyError,
    BlobItem,
    Document,
    FieldIndex,
    LocalOnlyError,
    LogEntry,
    QueueItem,
    ScoredDocument,
    VectorHit,
    VectorItem,
    connect,
    q,
)
from beaver.api import (
    BLOB_LOCAL_ONLY,
    BLOB_OPERATIONS,
    DICT_LOCAL_ONLY,
    DICT_OPERATIONS,
    DOCS_LOCAL_ONLY,
    DOCS_OPERATIONS,
    LIST_LOCAL_ONLY,
    LIST_OPERATIONS,
    LOG_LOCAL_ONLY,
    LOG_OPERATIONS,
    QUEUE_LOCAL_ONLY,
    QUEUE_OPERATIONS,
    SKETCH_LOCAL_ONLY,
    SKETCH_OPERATIONS,
    VECTOR_OPERATIONS,
)
from beaver.client import AsyncBeaverClient, BeaverClient
from beaver.server import create_app

API_KEY = "transport-contract-key"

# The repository root still carries the released 2.5 source. Pin the exact
# files that define the sketch wire, so a later edit to the reference fails
# this lane instead of silently measuring a different contract. The installed
# beaver-db==2.5.0 wheel has no RemoteSketch and no sketch decorators; only
# this source tree can drive the four sketch routes.
REFERENCE_25_SKETCH_SHA256 = (
    "579104237a621141d5719e47236f84f8b3beaf3c596000f48ed2e1958e237795"
)
REFERENCE_25_CLIENT_SHA256 = (
    "cc82ba4fc04d8be411bb12f1fa4e9ecf8f93f8e201d2becaba0c9c7a378e77c8"
)
REFERENCE_25_MANAGER_SHA256 = (
    "0877640a2ef4f9ddc6c4c222579d21f5917423297e47c41ad03f72ef143a3439"
)


def _sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _reference_root() -> Path:
    return Path(__file__).resolve().parents[3]


class _SearchCounter:
    """ASGI wrapper that records document search requests reaching the server."""

    def __init__(self, app):
        self.app = app
        self.paths: list[str] = []

    async def __call__(self, scope, receive, send):
        if scope["type"] == "http" and scope["path"].endswith("/search"):
            self.paths.append(scope["path"])
        await self.app(scope, receive, send)


class _RequestCounter:
    """ASGI wrapper that records every HTTP request reaching the server."""

    def __init__(self, app):
        self.app = app
        self.requests: list[tuple[str, str]] = []

    async def __call__(self, scope, receive, send):
        if scope["type"] == "http":
            self.requests.append((scope["method"], scope["path"]))
        await self.app(scope, receive, send)


class LoopbackServer:
    """A real uvicorn server on its own event loop and loopback port."""

    def __init__(
        self,
        path: Path,
        *,
        api_key: str | None = API_KEY,
        read_only=False,
        record_search=False,
        record_requests=False,
    ):
        self.path = Path(path)
        self.api_key = api_key
        self.read_only = read_only
        self.record_search = record_search
        self.record_requests = record_requests
        self.counter: _SearchCounter | None = None
        self.requests: _RequestCounter | None = None
        self.base_url: str | None = None
        self.app = None
        self.server = None
        self.error: BaseException | None = None
        self.ready = threading.Event()
        self.thread = threading.Thread(target=self._run, daemon=True)

    def _run(self):
        try:
            asyncio.run(self._serve())
        except BaseException as error:  # surfaced by start()
            self.error = error
            self.ready.set()

    async def _serve(self):
        db = await AsyncBeaverDB(str(self.path), read_only=self.read_only).connect()
        try:
            self.app = create_app(db, api_key=self.api_key)
            app = self.app
            if self.record_search:
                self.counter = _SearchCounter(app)
                app = self.counter
            if self.record_requests:
                self.requests = _RequestCounter(app)
                app = self.requests
            config = uvicorn.Config(
                app,
                host="127.0.0.1",
                port=0,
                log_level="error",
                lifespan="off",
            )
            self.server = uvicorn.Server(config)
            task = asyncio.create_task(self.server.serve())
            for _ in range(500):
                if self.server.started:
                    break
                await asyncio.sleep(0.01)
            else:
                raise RuntimeError("loopback server did not start")
            port = self.server.servers[0].sockets[0].getsockname()[1]
            self.base_url = f"http://127.0.0.1:{port}"
            self.ready.set()
            await task
        finally:
            await db.close()

    def start(self) -> str:
        self.thread.start()
        if not self.ready.wait(15):
            raise RuntimeError("loopback server did not become ready")
        if self.error is not None:
            raise self.error
        assert self.base_url is not None
        return self.base_url

    def stop(self):
        if self.server is not None:
            self.server.should_exit = True
        self.thread.join(timeout=15)
        if self.thread.is_alive():
            raise RuntimeError("loopback server did not stop")


@pytest.fixture
def wire(tmp_path):
    server = LoopbackServer(tmp_path / "wire.db")
    base_url = server.start()
    try:
        yield server, base_url
    finally:
        server.stop()


@pytest.fixture
def counted_wire(tmp_path):
    server = LoopbackServer(tmp_path / "counted-wire.db", record_search=True)
    base_url = server.start()
    try:
        yield server, base_url
    finally:
        server.stop()


@pytest.fixture
def request_wire(tmp_path):
    server = LoopbackServer(
        tmp_path / "request-wire.db", record_search=True, record_requests=True
    )
    base_url = server.start()
    try:
        yield server, base_url
    finally:
        server.stop()


def test_server_publishes_openapi_behind_bearer_auth(wire):
    """The documented GET /openapi.json works on the installed server.

    This is the request that failed with a 500 when FastAPI and
    opentelemetry-api disagreed on get_logger(): the ASGI application raised
    before routing, so every request — including the OpenAPI document —
    returned 500.
    """
    import beaver

    server, base_url = wire
    with httpx.Client(base_url=base_url, timeout=10) as client:
        assert client.get("/openapi.json").status_code == 401
        wrong = {"Authorization": "Bearer not-the-key"}
        assert client.get("/openapi.json", headers=wrong).status_code == 401

        document = client.get(
            "/openapi.json", headers={"Authorization": f"Bearer {API_KEY}"}
        )
        assert document.status_code == 200, document.text[:500]
        schema = document.json()
        assert schema["info"]["title"] == "beaver"
        assert schema["info"]["version"] == beaver.__version__
        assert "/dicts/{name}/{key}" in schema["paths"]


@pytest.mark.asyncio
async def test_remote_dict_roundtrip_reaches_native_storage(wire):
    server, base_url = wire
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    remote = client.dict("remote")
    try:
        assert await remote.count() == 0
        await remote.set("alpha", {"n": 1})
        assert await remote.get("alpha") == {"n": 1}
        assert await remote.fetch("missing", 7) == 7
        assert await remote.contains("alpha") is True
        assert await remote.count() == 1
        await remote.set("ttl", "soon", ttl_seconds=60)
        assert await remote.pop("ttl") == "soon"
        assert await remote.contains("ttl") is False

        await remote.set("durable", {"v": 42})
        with sqlite3.connect(server.path, timeout=5) as raw:
            row = raw.execute(
                "SELECT value FROM __beaver_dicts__ WHERE dict_name = ? AND key = ?",
                ("remote", "durable"),
            ).fetchone()
        assert row is not None
        assert json.loads(row[0]) == {"v": 42}

        await remote.delete("alpha")
        with pytest.raises(KeyError):
            await remote.get("alpha")
        await remote.clear()
        assert await remote.count() == 0
    finally:
        await client.close()


@pytest.mark.asyncio
async def test_remote_list_roundtrip_ordering_and_storage(wire):
    server, base_url = wire
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    values = client.list("remote-list")
    try:
        assert await values.count() == 0
        assert await values.pop() is None
        assert await values.deque() is None

        await values.push(2)
        await values.push(3)
        await values.prepend(1)
        await values.insert(1, 9)
        assert [await values.get(index) for index in range(4)] == [1, 9, 2, 3]
        assert await values.get(-1) == 3
        assert await values.contains(9) is True
        assert await values.contains(8) is False
        assert await values.count() == 4

        await values.set(0, 7)
        assert await values.get(0) == 7
        assert await values.pop() == 3
        assert await values.deque() == 7
        await values.delete(0)
        assert await values.count() == 1
        assert await values.get(0) == 2

        with sqlite3.connect(server.path, timeout=5) as raw:
            rows = raw.execute(
                "SELECT item_value FROM __beaver_lists__ "
                "WHERE list_name = ? ORDER BY item_order",
                ("remote-list",),
            ).fetchall()
        assert [json.loads(row[0]) for row in rows] == [2]

        await values.clear()
        assert await values.count() == 0
        assert await values.pop() is None
        assert await values.deque() is None
    finally:
        await client.close()


@pytest.mark.asyncio
async def test_remote_queue_roundtrip_ordering_empty_and_storage(wire):
    server, base_url = wire
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    queue = client.queue("remote-queue")
    try:
        await queue.clear()
        assert await queue.count() == 0
        assert await queue.peek() is None

        await queue.put({"n": "second"}, 1)
        await queue.put({"n": "first"}, 1)
        await queue.put({"n": "high"}, 2)
        peeked = await queue.peek()
        assert isinstance(peeked, QueueItem)
        assert peeked.priority == 1.0
        assert peeked.timestamp > 0
        assert peeked.data == {"n": "second"}
        assert await queue.count() == 3

        received = [await queue.get(), await queue.get(block=False)]
        assert [item.data for item in received] == [
            {"n": "second"},
            {"n": "first"},
        ]
        assert received[0].timestamp <= received[1].timestamp
        with sqlite3.connect(server.path, timeout=5) as raw:
            rows = raw.execute(
                "SELECT priority, data FROM __beaver_priority_queues__ "
                "WHERE queue_name = ? ORDER BY priority, timestamp, rowid",
                ("remote-queue",),
            ).fetchall()
        assert [(row[0], json.loads(row[1])) for row in rows] == [(2.0, {"n": "high"})]

        assert (await queue.get(block=False)).data == {"n": "high"}
        with pytest.raises(IndexError):
            await queue.get(block=False)
        with pytest.raises(TimeoutError):
            await queue.get(timeout=0.05)
        await queue.clear()
        assert await queue.count() == 0
    finally:
        await client.close()


@pytest.mark.asyncio
async def test_remote_log_fields_ordering_range_and_storage(wire):
    server, base_url = wire
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    log = client.log("remote-log")
    try:
        await log.clear()
        assert await log.count() == 0
        assert await log.range() == []
        assert await log.indexes() == []

        await log.log({"n": 2}, timestamp=20.0)
        await log.log({"n": 1}, timestamp=10.0)
        rows = await log.range()
        assert rows == [
            LogEntry(10.0, {"n": 1}),
            LogEntry(20.0, {"n": 2}),
        ]
        limited = await log.range(start=10.0, end=20.0, limit=1)
        assert limited == [LogEntry(10.0, {"n": 1})]
        assert await log.count() == 2

        with sqlite3.connect(server.path, timeout=5) as raw:
            stored = raw.execute(
                "SELECT timestamp, data FROM __beaver_logs__ "
                "WHERE log_name = ? ORDER BY timestamp",
                ("remote-log",),
            ).fetchall()
        assert [(row[0], json.loads(row[1])) for row in stored] == [
            (10.0, {"n": 1}),
            (20.0, {"n": 2}),
        ]

        await log.clear()
        assert await log.count() == 0
        assert await log.range() == []
    finally:
        await client.close()


@pytest.mark.asyncio
async def test_remote_log_indexes_read_the_declared_manifest(tmp_path):
    path = tmp_path / "indexed.db"
    async with AsyncBeaverDB(str(path)) as db:
        seeded = db.log("remote-indexed", indexed=["actor"])
        await seeded.log({"actor": "ada", "n": 1})

    server = LoopbackServer(path)
    base_url = server.start()
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    try:
        indexes = await client.log("remote-indexed").indexes()
        assert [(index.field, index.declared, index.rows) for index in indexes] == [
            ("actor", True, 1)
        ]
        assert isinstance(indexes[0], FieldIndex)
    finally:
        await client.close()
        server.stop()


@pytest.mark.asyncio
async def test_remote_sketch_roundtrip_membership_count_clear_and_storage(tmp_path):
    path = tmp_path / "sketch.db"
    server = LoopbackServer(path)
    base_url = server.start()
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    seen = client.sketch("remote-sketch", capacity=10_000)
    try:
        assert await seen.count() == 0
        assert await seen.contains("alpha") is False

        await seen.add("alpha")
        await seen.add("beta")
        assert await seen.contains("alpha") is True
        assert await seen.contains("beta") is True
        assert await seen.contains("gamma") is False
        assert 1 <= await seen.count() <= 4

        await seen.clear()
        assert await seen.count() == 0
        assert await seen.contains("alpha") is False

        # A new add stays buffered until the database closes; the close flushes
        # it, which is how a caller reaches the native row between requests.
        await seen.add("durable")
    finally:
        await client.close()
        server.stop()

    with sqlite3.connect(path, timeout=5) as raw:
        row = raw.execute(
            "SELECT type, data FROM __beaver_sketches__ WHERE name = ?",
            ("remote-sketch",),
        ).fetchone()
    assert row is not None
    assert row[0] == "approx_set"
    assert len(row[1]) > 64


@pytest.mark.asyncio
async def test_remote_sketch_route_shape_and_factory_parameters(wire):
    server, base_url = wire
    headers = {"Authorization": f"Bearer {API_KEY}"}
    factory = {"capacity": json.dumps(10_000), "error_rate": json.dumps(0.01)}
    async with httpx.AsyncClient(base_url=base_url) as http:
        response = await http.post(
            "/sketches/wire/item/add",
            headers=headers,
            params=factory,
            json={"item": "ada"},
        )
        assert response.status_code == 200
        assert response.text == "null"

        response = await http.get(
            "/sketches/wire/item/contains",
            headers=headers,
            params={**factory, "item": json.dumps("ada")},
        )
        assert response.status_code == 200
        assert response.json() is True

        response = await http.get(
            "/sketches/wire/count", headers=headers, params=factory
        )
        assert response.status_code == 200
        assert response.json() == 1

        response = await http.post(
            "/sketches/wire/clear", headers=headers, params=factory
        )
        assert response.status_code == 200
        assert response.text == "null"

    paths = set(server.app.openapi()["paths"])
    assert {
        "/sketches/{name}/item/add",
        "/sketches/{name}/item/contains",
        "/sketches/{name}/count",
        "/sketches/{name}/clear",
    } <= paths
    # The reviewed 2.5 factory parameters are the only shape controls. There
    # is no encoding parameter, so a JSON sketch is local-only.
    parameters = {
        parameter["name"]
        for operation in server.app.openapi()["paths"][
            "/sketches/{name}/count"
        ].values()
        for parameter in operation.get("parameters", [])
    }
    assert "encoding" not in parameters, parameters
    assert parameters <= {"name", "capacity", "error_rate"}, parameters


@pytest.mark.asyncio
async def test_remote_sketch_failures_stay_typed(wire):
    server, base_url = wire
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    raw = client.sketch("raw-items", capacity=10_000)
    shaped = client.sketch("shaped", capacity=1_000)
    try:
        with pytest.raises(TypeError, match="encoding='json'"):
            await raw.add({"a": 1})
        with pytest.raises(TypeError, match="encoding='json'"):
            await raw.contains({"a": 1})

        await shaped.add("member")
        # The native engine refuses a different shape by name instead of
        # silently opening a second sketch with the caller's options.
        with pytest.raises(ValueError, match="different options"):
            await client.sketch("shaped", capacity=2_000).count()

        async with httpx.AsyncClient(base_url=base_url) as http:
            response = await http.post(
                "/sketches/missing/item/add",
                headers={"Authorization": f"Bearer {API_KEY}"},
                params={"capacity": json.dumps(10_000)},
                json={},
            )
        assert response.status_code == 400
        assert response.json()["error"] == "ValueError"
    finally:
        await client.close()


def _sketch_row(path: Path, name: str):
    with sqlite3.connect(path, timeout=5) as raw:
        return raw.execute(
            "SELECT capacity, error_rate, data FROM __beaver_sketches__ WHERE name = ?",
            (name,),
        ).fetchone()


@pytest.mark.asyncio
async def test_remote_sketch_error_rate_mismatch_keeps_the_native_row(tmp_path):
    path = tmp_path / "rate-wire.db"
    server = LoopbackServer(path)
    base_url = server.start()
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    try:
        seen = client.sketch("rate-wire", capacity=50_000, error_rate=0.005)
        await seen.add("member")
    finally:
        await client.close()
        server.stop()

    before = _sketch_row(path, "rate-wire")
    assert before is not None
    assert len(before[2]) > 64
    assert abs(before[1] - 0.005) < 1e-9

    server = LoopbackServer(path)
    base_url = server.start()
    async_client = AsyncBeaverClient(base_url, api_key=API_KEY)
    sync_client = connect(base_url, sync=True, api_key=API_KEY)
    try:
        for action in ("contains", "count", "add", "clear"):
            wrong = async_client.sketch("rate-wire", capacity=50_000, error_rate=0.02)
            with pytest.raises(ValueError, match="different options"):
                if action == "contains":
                    await wrong.contains("member")
                elif action == "count":
                    await wrong.count()
                elif action == "add":
                    await wrong.add("refused")
                else:
                    await wrong.clear()
            assert _sketch_row(path, "rate-wire") == before

        for action in ("contains", "count", "add", "clear"):
            wrong = sync_client.sketch("rate-wire", capacity=50_000, error_rate=0.02)
            with pytest.raises(ValueError, match="different options"):
                if action == "contains":
                    wrong.contains("member")
                elif action == "count":
                    wrong.count()
                elif action == "add":
                    wrong.add("refused")
                else:
                    wrong.clear()
            assert _sketch_row(path, "rate-wire") == before

        # An invalid rate fails before the DELETE too.
        invalid = sync_client.sketch("rate-wire", capacity=50_000, error_rate=2.0)
        with pytest.raises(ValueError, match="membership error"):
            invalid.clear()
        assert _sketch_row(path, "rate-wire") == before

        headers = {"Authorization": f"Bearer {API_KEY}"}
        async with httpx.AsyncClient(base_url=base_url) as http:
            response = await http.post(
                "/sketches/rate-wire/clear",
                headers=headers,
                params={
                    "capacity": json.dumps(50_000),
                    "error_rate": json.dumps(0.02),
                },
            )
        assert response.status_code == 400
        assert response.json()["error"] == "ValueError"
        assert _sketch_row(path, "rate-wire") == before
    finally:
        await async_client.close()
        sync_client.close()
        server.stop()

    # A different caller after a server close/reopen still sees the row and
    # the original rate.
    server = LoopbackServer(path)
    base_url = server.start()
    reopened = AsyncBeaverClient(base_url, api_key=API_KEY)
    try:
        same = reopened.sketch("rate-wire", capacity=50_000, error_rate=0.005)
        assert await same.contains("member") is True
        assert await same.count() >= 1
        assert _sketch_row(path, "rate-wire") == before
    finally:
        await reopened.close()
        server.stop()


@pytest.mark.asyncio
async def test_source_25_client_drives_the_sketch_wire(tmp_path):
    reference = os.environ.get("REFERENCE_PYTHON")
    if not reference:
        pytest.skip("REFERENCE_PYTHON is not configured")
    root = _reference_root()
    assert _sha256(root / "beaver" / "sketches.py") == REFERENCE_25_SKETCH_SHA256
    assert _sha256(root / "beaver" / "client.py") == REFERENCE_25_CLIENT_SHA256
    assert _sha256(root / "beaver" / "manager.py") == REFERENCE_25_MANAGER_SHA256

    probe = Path(__file__).with_name("probe_source_transport_25.py")
    path = tmp_path / "source25.db"
    server = LoopbackServer(path)
    base_url = server.start()
    client = None
    try:
        result = subprocess.run(
            [
                reference,
                str(probe),
                "--source",
                str(root),
                "--base-url",
                base_url,
                "--api-key",
                API_KEY,
            ],
            capture_output=True,
            text=True,
            timeout=120,
        )
        assert result.returncode == 0, result.stderr
        payload = json.loads(result.stdout.strip().splitlines()[-1])
        assert payload["version"] == "2.5.0", payload
        assert (
            Path(payload["beaver_file"]).resolve()
            == (root / "beaver" / "__init__.py").resolve()
        ), payload
        assert payload["has_sketch_wire"] is True, payload
        assert payload["sketch_sha256"] == REFERENCE_25_SKETCH_SHA256, payload
        assert payload["client_sha256"] == REFERENCE_25_CLIENT_SHA256, payload
        assert payload["manager_sha256"] == REFERENCE_25_MANAGER_SHA256, payload
        assert payload["checks"] and all(payload["checks"].values()), payload

        # A 3.0 async caller sees what the 2.5 source client wrote, including
        # the buffers that the server has not flushed yet.
        client = AsyncBeaverClient(base_url, api_key=API_KEY)
        for name, member in (
            ("source25-async", "async-member"),
            ("source25-sync", "sync-member"),
        ):
            seen = client.sketch(name, capacity=50_000, error_rate=0.005)
            assert await seen.contains(member) is True
            assert await seen.count() >= 1
    finally:
        if client is not None:
            await client.close()
        server.stop()

    # The server close flushed the pending adds. The row carries the
    # nondefault rate and a native 3.0 payload, not a 2.5 bare blob.
    for name in ("source25-async", "source25-sync"):
        row = _sketch_row(path, name)
        assert row is not None
        assert row[0] == 50_000
        assert abs(row[1] - 0.005) < 1e-9
        assert len(row[2]) > 64
        assert row[2][:4] == b"BVSK"


def test_installed_25_wheel_has_no_sketch_wire(tmp_path):
    reference = os.environ.get("REFERENCE_PYTHON")
    if not reference:
        pytest.skip("REFERENCE_PYTHON is not configured")
    script = (
        "from importlib.metadata import version;"
        "from beaver.client import AsyncBeaverClient;"
        "import beaver.client as client;"
        "assert version('beaver-db') == '2.5.0', version('beaver-db');"
        "assert not hasattr(AsyncBeaverClient, 'sketch');"
        "assert not hasattr(client, 'RemoteSketch');"
        "print('installed 2.5.0 has no sketch wire')"
    )
    result = subprocess.run(
        [reference, "-I", "-c", script],
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode == 0, result.stderr
    assert "no sketch wire" in result.stdout


def _registry_probe(*arguments):
    reference = os.environ.get("REFERENCE_PYTHON")
    if not reference:
        pytest.skip("REFERENCE_PYTHON is not configured")
    probe = Path(__file__).with_name("probe_transport_registry_25.py")
    result = subprocess.run(
        [reference, str(probe), *arguments],
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode == 0, result.stderr
    return json.loads(result.stdout.strip().splitlines()[-1])


def _assert_registry(measured, expected):
    for family, (operations, local_only) in expected.items():
        exposed = measured["families"][family]["exposed"]
        assert set(exposed) == {op.name for op in operations}, family
        for op in operations:
            assert exposed[op.name]["path"] == op.path, (family, op.name)
            assert exposed[op.name]["method"] == op.method, (family, op.name)
        # Verbatim, dictionary included: a reworded refusal is drift.
        assert measured["families"][family]["local_only"] == local_only, family
    total = sum(len(operations) for operations, _ in expected.values())
    measured_total = sum(
        len(family["exposed"]) for family in measured["families"].values()
    )
    assert measured_total == total


def test_registry_matches_installed_25_metadata():
    measured = _registry_probe()
    assert measured["version"] == "2.5.0", measured
    assert "site-packages" in measured["source"], measured

    _assert_registry(
        measured,
        {
            "dict": (DICT_OPERATIONS, DICT_LOCAL_ONLY),
            "list": (LIST_OPERATIONS, LIST_LOCAL_ONLY),
            "queue": (QUEUE_OPERATIONS, QUEUE_LOCAL_ONLY),
            "log": (LOG_OPERATIONS, LOG_LOCAL_ONLY),
        },
    )
    # Installed 2.5.0 predates the sketch routes; the module has no decorator.
    assert measured["families"]["sketch"] == {"exposed": {}, "local_only": {}}
    assert sum(len(family["exposed"]) for family in measured["families"].values()) == 29


def test_registry_matches_25_main_source_with_sketch():
    root = Path(__file__).resolve().parents[3]
    measured = _registry_probe("--source", str(root))
    assert measured["version"] == "2.5.0", measured
    assert (
        Path(measured["source"]).resolve()
        == (root / "beaver" / "__init__.py").resolve()
    ), measured

    _assert_registry(
        measured,
        {
            "dict": (DICT_OPERATIONS, DICT_LOCAL_ONLY),
            "list": (LIST_OPERATIONS, LIST_LOCAL_ONLY),
            "queue": (QUEUE_OPERATIONS, QUEUE_LOCAL_ONLY),
            "log": (LOG_OPERATIONS, LOG_LOCAL_ONLY),
            "sketch": (SKETCH_OPERATIONS, SKETCH_LOCAL_ONLY),
        },
    )
    assert sum(len(family["exposed"]) for family in measured["families"].values()) == 33


def test_c14_operation_accounting_is_exact():
    assert len(BLOB_OPERATIONS) == 10
    assert len(DOCS_OPERATIONS) == 7
    assert len(VECTOR_OPERATIONS) == 6
    assert set(BLOB_LOCAL_ONLY) == {"batched", "dump", "load"}
    assert set(DOCS_LOCAL_ONLY) == {"batched", "dump", "load"}
    assert {op.name for op in BLOB_OPERATIONS}.isdisjoint(BLOB_LOCAL_ONLY)
    assert {op.name for op in DOCS_OPERATIONS}.isdisjoint(DOCS_LOCAL_ONLY)
    # documents.query is a builder over search, not a route or a refusal;
    # dict.is_system is a pure local predicate with no route.
    assert "query" not in {op.name for op in DOCS_OPERATIONS}
    assert "query" not in DOCS_LOCAL_ONLY
    routes = len(BLOB_OPERATIONS) + len(DOCS_OPERATIONS) + len(VECTOR_OPERATIONS)
    assert routes == 23
    # 23 routes + six local-only refusals + query + is_system = 31 C14 rows.
    assert routes + len(BLOB_LOCAL_ONLY) + len(DOCS_LOCAL_ONLY) + 2 == 31


@pytest.mark.asyncio
async def test_wire_shape_and_typed_failures(wire):
    server, base_url = wire
    headers = {"Authorization": f"Bearer {API_KEY}"}
    async with httpx.AsyncClient(base_url=base_url) as http:
        response = await http.put(
            "/dicts/shape/key",
            headers=headers,
            json={"value": {"n": 1}, "ttl_seconds": None},
        )
        assert response.status_code == 200
        assert response.text == "null"

        response = await http.get("/dicts/shape/key", headers=headers)
        assert response.status_code == 200
        assert response.json() == {"n": 1}

        response = await http.get(
            "/dicts/shape/key/fetch",
            headers=headers,
            params={"default": json.dumps(9)},
        )
        assert response.json() == {"n": 1}
        response = await http.get(
            "/dicts/shape/missing/fetch",
            headers=headers,
            params={"default": json.dumps(9)},
        )
        assert response.json() == 9

        response = await http.post(
            "/dicts/shape/key/pop", headers=headers, json={"default": None}
        )
        assert response.json() == {"n": 1}
        response = await http.get("/dicts/shape/key", headers=headers)
        assert response.status_code == 404
        assert response.json()["error"] == "KeyError"

        response = await http.get("/dicts/shape/count")
        assert response.status_code == 401
        assert response.json() == {
            "error": "AuthError",
            "message": "invalid or missing bearer token",
            "detail": None,
        }


@pytest.mark.asyncio
async def test_auth_permissions_and_native_refusals(wire):
    server, base_url = wire
    anonymous = AsyncBeaverClient(base_url)
    wrong = AsyncBeaverClient(base_url, api_key="wrong")
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    try:
        with pytest.raises(PermissionError):
            await anonymous.dict("auth").count()
        with pytest.raises(PermissionError):
            await wrong.dict("auth").count()
        with pytest.raises(PermissionError):
            await anonymous.list("auth").count()
        with pytest.raises(PermissionError):
            await anonymous.queue("auth").count()
        with pytest.raises(PermissionError):
            await anonymous.log("auth").count()
        with pytest.raises(PermissionError):
            await anonymous.sketch("auth").count()
        with pytest.raises(PermissionError):
            await wrong.sketch("auth").count()
        reserved = client.dict("__metadata__")
        with pytest.raises(ValueError, match="reserved dictionary namespace"):
            await reserved.set("k", 1)
        with sqlite3.connect(server.path, timeout=5) as raw:
            count = raw.execute(
                "SELECT COUNT(*) FROM __beaver_dicts__ WHERE dict_name = ?",
                ("__metadata__",),
            ).fetchone()[0]
        assert count == 0
    finally:
        await anonymous.close()
        await wrong.close()
        await client.close()


@pytest.mark.asyncio
async def test_encrypted_dict_secret_stays_off_the_url(wire):
    server, base_url = wire
    marker = "top-secret-value-9f3"
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    try:
        vault = client.dict("vault", secret="correct")
        await vault.set("k", marker)
        assert await vault.get("k") == marker
        with pytest.raises(ValueError):
            await client.dict("vault", secret="wrong").get("k")
        with pytest.raises(ValueError):
            await client.dict("vault").count()

        async with httpx.AsyncClient(base_url=base_url) as http:
            response = await http.get(
                "/dicts/vault/k",
                headers={
                    "Authorization": f"Bearer {API_KEY}",
                    "X-Beaver-Secret": "correct",
                },
            )
        assert response.status_code == 200
        assert response.json() == marker

        with sqlite3.connect(server.path, timeout=5) as raw:
            stored = raw.execute(
                "SELECT value FROM __beaver_dicts__ WHERE dict_name = ? AND key = ?",
                ("vault", "k"),
            ).fetchone()[0]
        assert marker not in stored
    finally:
        await client.close()


@pytest.mark.asyncio
async def test_local_only_methods_refuse_remotely(wire):
    server, base_url = wire
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    remote = client.dict("local")
    values = client.list("local")
    queue = client.queue("local")
    log = client.log("local")
    sketch = client.sketch("local")
    blob = client.blob("local")
    documents = client.docs("local")
    try:
        with pytest.raises(LocalOnlyError):
            async for _ in remote.keys():
                pass
        with pytest.raises(LocalOnlyError):
            async for _ in remote.values():
                pass
        with pytest.raises(LocalOnlyError):
            async for _ in remote.items():
                pass
        with pytest.raises(LocalOnlyError):
            await remote.dump()
        with pytest.raises(LocalOnlyError):
            await remote.load(io.StringIO(""))
        with pytest.raises(LocalOnlyError):
            remote.batched()

        with pytest.raises(LocalOnlyError):
            await values.dump()
        with pytest.raises(LocalOnlyError):
            await values.load(io.StringIO(""))
        with pytest.raises(LocalOnlyError):
            values.batched()

        with pytest.raises(LocalOnlyError):
            await queue.dump()
        with pytest.raises(LocalOnlyError):
            await queue.load(io.StringIO(""))

        with pytest.raises(LocalOnlyError):
            async for _ in log.live():
                pass
        with pytest.raises(LocalOnlyError):
            await log.dump()
        with pytest.raises(LocalOnlyError):
            await log.load(io.StringIO(""))
        with pytest.raises(LocalOnlyError):
            log.batched()
        with pytest.raises(LocalOnlyError):
            log.explain([])
        with pytest.raises(LocalOnlyError):
            log.reindex()
        with pytest.raises(LocalOnlyError):
            sketch.batched()

        with pytest.raises(LocalOnlyError):
            await blob.dump()
        with pytest.raises(LocalOnlyError):
            await blob.load(io.StringIO(""))
        with pytest.raises(LocalOnlyError):
            blob.batched()

        with pytest.raises(LocalOnlyError):
            await documents.dump()
        with pytest.raises(LocalOnlyError):
            await documents.load(io.StringIO(""))
        with pytest.raises(LocalOnlyError):
            documents.batched()

        # C14's is_system is local introspection, not a refusal and not a route.
        assert remote.is_system() is False
        assert client.dict("__metadata__").is_system() is True

        paths = set(server.app.openapi()["paths"])
        assert paths == _EXPECTED_PATHS
        operations = sum(
            len([m for m in item if m in {"get", "put", "post", "delete"}])
            for item in server.app.openapi()["paths"].values()
        )
        assert operations == 56
        assert len(server.app.openapi()["paths"]) == 47
        # The family counts in TRANSPORT.md (and PACKAGING.md) are measured
        # from this same OpenAPI document, not from the operation tables.
        families = {
            "dicts": 8,
            "lists": 11,
            "queues": 5,
            "logs": 5,
            "sketches": 4,
            "blobs": 10,
            "docs": 7,
            "vectors": 6,
        }
        measured = {
            family: sum(
                1
                for path, item in server.app.openapi()["paths"].items()
                if path.startswith(f"/{family}/")
                for method in item
                if method in {"get", "put", "post", "delete"}
            )
            for family in families
        }
        assert measured == families
        assert not any("is_system" in path for path in paths)
    finally:
        await client.close()


@pytest.mark.asyncio
async def test_c2_async_client_refuses_every_operation_without_a_request(
    request_wire, monkeypatch, tmp_path
):
    """All 21 C2 operations refuse, with no HTTP request and no local file."""

    server, base_url = request_wire
    client_dir = tmp_path / "client-cwd"
    client_dir.mkdir()
    monkeypatch.chdir(client_dir)
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    assert server.requests is not None
    before = len(server.requests.requests)
    try:
        for manager, operations in _C2_OPERATIONS.items():
            handle = getattr(client, manager)(f"c2-{manager}")
            for operation in operations:
                await _assert_async_refusal(handle, manager, operation)

        # The refusals happened in this process, before the wire.
        assert len(server.requests.requests) == before
        assert list(client_dir.iterdir()) == []

        # The same client still reaches the server for a WIRE family.
        control = client.dict("c2-control")
        await control.set("alive", 1)
        assert await control.get("alive") == 1
        assert len(server.requests.requests) > before
    finally:
        await client.close()


def test_c2_sync_client_refuses_every_operation_without_a_request(
    request_wire, monkeypatch, tmp_path
):
    """The blocking facade refuses the same matrix and still speaks the wire."""

    server, base_url = request_wire
    client_dir = tmp_path / "sync-client-cwd"
    client_dir.mkdir()
    monkeypatch.chdir(client_dir)
    client = BeaverClient(base_url, api_key=API_KEY)
    assert server.requests is not None
    before = len(server.requests.requests)
    try:
        for manager, operations in _C2_OPERATIONS.items():
            handle = getattr(client, manager)(f"c2-{manager}")
            for operation in operations:
                _assert_sync_refusal(handle, manager, operation)

        assert len(server.requests.requests) == before
        assert list(client_dir.iterdir()) == []

        control = client.dict("c2-sync-control")
        control.set("alive", 2)
        assert control.get("alive") == 2
        assert len(server.requests.requests) > before
    finally:
        client.close()


_C2_OPERATIONS = {
    "graph": {
        "link": lambda handle: handle.link("a", "b", "edge"),
        "unlink": lambda handle: handle.unlink("a", "b", "edge"),
        "linked": lambda handle: handle.linked("a", "b", "edge"),
        "get": lambda handle: handle.get("a", "b", "edge"),
        "children": lambda handle: handle.children("a"),
        "parents": lambda handle: handle.parents("b"),
        "edges": lambda handle: handle.edges("a"),
        "count": lambda handle: handle.count(),
        "clear": lambda handle: handle.clear(),
    },
    "channel": {
        "publish": lambda handle: handle.publish({"n": 1}),
        "listen": lambda handle: handle.listen(),
        "history": lambda handle: handle.history(),
        "clear": lambda handle: handle.clear(),
        "count": lambda handle: handle.count(),
    },
    "lock": {
        "renew": lambda handle: handle.renew(),
        "clear": lambda handle: handle.clear(),
        "acquire": lambda handle: handle.acquire(),
        "release": lambda handle: handle.release(),
    },
    "events": {
        "attach": lambda handle: handle.attach("topic", lambda event: None),
        "detach": lambda handle: handle.detach("topic", lambda event: None),
        "emit": lambda handle: handle.emit("topic", {"n": 1}),
    },
}
_C2_EXPECTED_OPERATIONS = 21
assert sum(len(value) for value in _C2_OPERATIONS.values()) == _C2_EXPECTED_OPERATIONS


async def _assert_async_refusal(handle, manager: str, operation: str):
    with pytest.raises(LocalOnlyError) as caught:
        result = _C2_OPERATIONS[manager][operation](handle)
        if hasattr(result, "__aiter__"):
            async for _ in result:
                pass
        else:
            await result
    _assert_c2_message(caught.value, manager, operation)


def _assert_sync_refusal(handle, manager: str, operation: str):
    with pytest.raises(LocalOnlyError) as caught:
        result = _C2_OPERATIONS[manager][operation](handle)
        if hasattr(result, "__iter__") and not isinstance(
            result, (str, bytes, dict, list, tuple)
        ):
            list(result)
    _assert_c2_message(caught.value, manager, operation)


def _assert_c2_message(error: LocalOnlyError, manager: str, operation: str):
    message = str(error)
    assert f"{manager}.{operation}()" in message, message
    assert "decision C2" in message, message


@pytest.mark.asyncio
async def test_sync_facade_and_connect(wire):
    server, base_url = wire
    async_client = connect(base_url, sync=False, api_key=API_KEY)
    assert isinstance(async_client, AsyncBeaverClient)
    try:
        await async_client.dict("async-connect").set("k", 1)
        assert await async_client.dict("async-connect").get("k") == 1
        await async_client.list("async-connect").push(1)
        assert await async_client.list("async-connect").get(0) == 1
        await async_client.queue("async-connect").put("a", 1)
        assert (await async_client.queue("async-connect").get()).data == "a"
        await async_client.log("async-connect").log({"n": 1}, timestamp=1.0)
        assert await async_client.log("async-connect").range() == [
            LogEntry(1.0, {"n": 1})
        ]
        seen = async_client.sketch("async-connect", capacity=10_000)
        await seen.add("member")
        assert await seen.contains("member") is True
        assert await seen.count() >= 1
        await seen.clear()
        assert await seen.count() == 0
    finally:
        await async_client.close()

    client = connect(base_url, sync=True, api_key=API_KEY)
    assert isinstance(client, BeaverClient)
    try:
        remote = client.dict("sync")
        remote.set("k", {"n": 1})
        assert remote.get("k") == {"n": 1}
        assert remote.count() == 1
        remote.clear()
        assert remote.count() == 0

        values = client.list("sync")
        values.push(2)
        values.prepend(1)
        assert [values.get(index) for index in range(2)] == [1, 2]
        assert values.pop() == 2
        values.clear()

        queue = client.queue("sync")
        queue.put({"n": 1}, 1)
        assert queue.peek().data == {"n": 1}
        assert queue.get().data == {"n": 1}
        queue.clear()

        log = client.log("sync")
        log.log({"n": 1}, timestamp=1.0)
        assert log.range() == [LogEntry(1.0, {"n": 1})]
        log.clear()

        sketch = client.sketch("sync", capacity=10_000)
        sketch.add("member")
        assert sketch.contains("member") is True
        assert sketch.count() >= 1
        sketch.clear()
        assert sketch.count() == 0

        blob = client.blob("sync-binary")
        blob.put("payload", b"\x00\xffsync\x00")
        assert blob.get("payload") == b"\x00\xffsync\x00"
        assert blob.contains("payload") is True
        assert blob.count() == 1
        assert list(blob.keys()) == ["payload"]
        blob.delete("payload")
        assert blob.count() == 0

        vectors = client.vectors("sync-vectors", dim=2, metric="cosine")
        vectors.set("first", [1.0, 0.0], {"tag": "first"})
        vectors.set("second", [0.0, 1.0])
        hits, stats = vectors.near([1.0, 0.0], k=1)
        assert [hit.id for hit in hits] == ["first"]
        assert hits[0].distance == 0.0
        assert hits[0].score == 0.0
        assert stats["exact"] is True
        assert vectors.get("first").metadata == {"tag": "first"}
        assert vectors.count() == 2
        vectors.delete("second")
        assert vectors.count() == 1
    finally:
        client.close()


@pytest.mark.asyncio
async def test_sync_document_builder_stays_lazy_through_chain_execution_and_reuse(
    counted_wire,
):
    server, base_url = counted_wire
    async_client = AsyncBeaverClient(base_url, api_key=API_KEY)
    try:
        documents = async_client.docs("lazy")
        for rank in range(9):
            await documents.index(
                id=f"d{rank}",
                body={
                    "title": "alpha" if rank % 2 == 0 else "beta",
                    "rank": rank,
                },
            )
    finally:
        await async_client.close()
    assert server.counter is not None
    assert server.counter.paths == []

    client = connect(base_url, sync=True, api_key=API_KEY)
    assert isinstance(client, BeaverClient)
    try:
        builder = client.docs("lazy").query()
        assert not isinstance(builder, list)
        chained = builder.where(q().rank >= 2).sort(rank="DESC").limit(2).offset(1)
        # Creating and chaining a builder is local work: no search may reach
        # the server before execution.
        assert not isinstance(chained, list)
        assert server.counter.paths == []

        rows = chained.execute()
        assert isinstance(rows, list)
        # Filtered ranks 2..8 sorted DESC, then paged: 8, 7, 6, 5, 4, 3, 2
        # with offset 1 and limit 2 yields ranks 7 and 6.
        assert [row.document.id for row in rows] == ["d7", "d6"]
        assert [row.document.body["rank"] for row in rows] == [7, 6]
        assert all(row.score is None for row in rows)
        assert server.counter.paths == ["/docs/lazy/search"]

        fts_builder = client.docs("lazy").query().fts("alpha", on=["title"])
        assert server.counter.paths == ["/docs/lazy/search"]
        assert [row.document.id for row in fts_builder.execute()] == [
            "d0",
            "d2",
            "d4",
            "d6",
            "d8",
        ]
        assert server.counter.paths == ["/docs/lazy/search"] * 2

        # Synchronous iteration executes once and keeps the builder's order.
        iterated = client.docs("lazy").query().where(q().rank < 3).sort(rank="ASC")
        assert [row.document.id for row in iterated] == ["d0", "d1", "d2"]
        assert server.counter.paths == ["/docs/lazy/search"] * 3

        # Reusing the same builder after a write observes the mutation and
        # re-applies every accumulated clause.
        client.docs("lazy").index(id="d9", body={"title": "alpha", "rank": 9})
        assert [row.document.id for row in chained.execute()] == ["d8", "d7"]
        assert server.counter.paths == ["/docs/lazy/search"] * 4

        # The same fluent surface stays lazy on the synchronous local handle,
        # and it never reaches the remote server.
        local = connect(str(server.path), sync=True)
        try:
            local_builder = (
                local.docs("lazy").query().where(q().rank >= 8).sort(rank="ASC")
            )
            assert server.counter.paths == ["/docs/lazy/search"] * 4
            assert [row.document.id for row in local_builder.execute()] == ["d8", "d9"]
            assert server.counter.paths == ["/docs/lazy/search"] * 4
        finally:
            local.close()

        # The async remote path still awaits the builder directly.
        async_client = AsyncBeaverClient(base_url, api_key=API_KEY)
        try:
            async_builder = async_client.docs("lazy").query().where(q().rank == 9)
            assert server.counter.paths == ["/docs/lazy/search"] * 4
            assert [row.document.id for row in await async_builder] == ["d9"]
            assert server.counter.paths == ["/docs/lazy/search"] * 5
        finally:
            await async_client.close()
    finally:
        client.close()


@pytest.mark.asyncio
async def test_read_only_server_denies_writes(tmp_path):
    path = tmp_path / "readonly.db"
    async with AsyncBeaverDB(str(path)) as db:
        await db.dict("d").set("k", 1)
        await db.list("l").push(1)
        await db.queue("q").put("a", 1)
        await db.log("g").log({"n": 1}, timestamp=1.0)
        sketch = db.sketch("s", capacity=1_000_000, error_rate=0.01)
        await sketch.add("member")
        await sketch.flush()

    server = LoopbackServer(path, read_only=True)
    base_url = server.start()
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    try:
        remote = client.dict("d")
        assert await remote.get("k") == 1
        with pytest.raises(BeaverReadOnlyError):
            await remote.set("k", 2)
        assert await client.list("l").get(0) == 1
        with pytest.raises(BeaverReadOnlyError):
            await client.list("l").push(2)
        assert (await client.queue("q").peek()).data == "a"
        with pytest.raises(BeaverReadOnlyError):
            await client.queue("q").put("b", 1)
        assert await client.log("g").range() == [LogEntry(1.0, {"n": 1})]
        with pytest.raises(BeaverReadOnlyError):
            await client.log("g").log({"n": 2}, timestamp=2.0)
        seen = client.sketch("s")
        assert await seen.contains("member") is True
        assert await seen.count() >= 1
        with pytest.raises(BeaverReadOnlyError):
            await seen.add("other")
        with pytest.raises(BeaverReadOnlyError):
            await seen.clear()
        async with httpx.AsyncClient(base_url=base_url) as http:
            response = await http.put(
                "/dicts/d/k",
                headers={"Authorization": f"Bearer {API_KEY}"},
                json={"value": 2},
            )
        assert response.status_code == 403
        assert response.json()["error"] == "BeaverReadOnlyError"
    finally:
        await client.close()
        server.stop()


@pytest.mark.asyncio
async def test_installed_25_client_drives_the_30_server(wire):
    server, base_url = wire
    reference = os.environ.get("REFERENCE_PYTHON")
    if not reference:
        pytest.skip("REFERENCE_PYTHON is not configured")
    probe = Path(__file__).with_name("probe_transport_25.py")
    result = subprocess.run(
        [
            reference,
            str(probe),
            "--base-url",
            base_url,
            "--api-key",
            API_KEY,
        ],
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode == 0, result.stderr
    payload = json.loads(result.stdout.strip().splitlines()[-1])
    assert payload["checks"] and all(payload["checks"].values()), payload


_EXPECTED_PATHS = {
    "/dicts/{name}/clear",
    "/dicts/{name}/count",
    "/dicts/{name}/{key}",
    "/dicts/{name}/{key}/contains",
    "/dicts/{name}/{key}/fetch",
    "/dicts/{name}/{key}/pop",
    "/lists/{name}/clear",
    "/lists/{name}/contains",
    "/lists/{name}/count",
    "/lists/{name}/deque",
    "/lists/{name}/insert/{index}",
    "/lists/{name}/item/{index}",
    "/lists/{name}/pop",
    "/lists/{name}/prepend",
    "/lists/{name}/push",
    "/queues/{name}/clear",
    "/queues/{name}/count",
    "/queues/{name}/get",
    "/queues/{name}/peek",
    "/queues/{name}/put",
    "/logs/{name}/clear",
    "/logs/{name}/count",
    "/logs/{name}/indexes",
    "/logs/{name}/log",
    "/logs/{name}/range",
    "/sketches/{name}/item/add",
    "/sketches/{name}/item/contains",
    "/sketches/{name}/count",
    "/sketches/{name}/clear",
    "/blobs/{name}/clear",
    "/blobs/{name}/count",
    "/blobs/{name}/keys",
    "/blobs/{name}/items",
    "/blobs/{name}/{key}",
    "/blobs/{name}/{key}/contains",
    "/blobs/{name}/{key}/fetch",
    "/blobs/{name}/{key}/set",
    "/docs/{name}/clear",
    "/docs/{name}/count",
    "/docs/{name}/get_many",
    "/docs/{name}/index",
    "/docs/{name}/search",
    "/docs/{name}/{id}",
    "/vectors/{name}/clear",
    "/vectors/{name}/count",
    "/vectors/{name}/near",
    "/vectors/{name}/{id}",
}


class _Record(BaseModel):
    title: str
    rank: int


class _Meta(BaseModel):
    tag: str
    n: int


@pytest.mark.asyncio
async def test_remote_blob_exact_binary_metadata_iteration_and_cross_handle(wire):
    server, base_url = wire
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    blob = client.blob("binary")
    payloads = {
        "empty": b"",
        "controls": b"\x00\x01\xff\xfe\x00binary\x00",
        "all": bytes(range(256)) * 3,
    }
    try:
        for key, data in payloads.items():
            await blob.put(key, data, {"key": key, "size": len(data)})
        await blob.set("plain", b"plain")

        assert await blob.count() == 4
        assert await blob.contains("controls") is True
        assert await blob.contains("missing") is False
        assert [key async for key in blob.keys()] == [
            "empty",
            "controls",
            "all",
            "plain",
        ]
        for key, data in payloads.items():
            assert await blob.get(key) == data
            item = await blob.fetch(key)
            assert isinstance(item, BlobItem)
            assert item.key == key
            assert item.data == data
            assert item.metadata == {"key": key, "size": len(data)}
        assert await blob.fetch("plain") == BlobItem("plain", b"plain", None)
        assert [(key, data) async for key, data in blob.items()] == [
            ("empty", b""),
            ("controls", payloads["controls"]),
            ("all", payloads["all"]),
            ("plain", b"plain"),
        ]

        # The server wrote the native row; a second local native handle reads
        # the same bytes and metadata, and its write is visible remotely.
        async with AsyncBeaverDB(server.path) as local:
            local_blob = local.blob("binary")
            assert await local_blob.get("controls") == payloads["controls"]
            assert (await local_blob.fetch("all")).metadata == {
                "key": "all",
                "size": len(payloads["all"]),
            }
            await local_blob.put("from-local", b"\x00local\xff", {"side": "local"})
        assert await blob.get("from-local") == b"\x00local\xff"
        assert (await blob.fetch("from-local")).metadata == {"side": "local"}

        with pytest.raises(KeyError):
            await blob.get("missing")
        with pytest.raises(KeyError):
            await blob.fetch("missing")
        with pytest.raises(KeyError):
            await blob.delete("missing")
        await blob.delete("plain")
        assert await blob.contains("plain") is False
        await blob.clear()
        assert await blob.count() == 0
        assert [key async for key in blob.keys()] == []
    finally:
        await client.close()


@pytest.mark.asyncio
async def test_remote_documents_filtering_ordering_model_and_cross_handle(wire):
    server, base_url = wire
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    documents = client.docs("docs")
    try:
        alpha = await documents.index(
            id="a", body={"title": "alpha beta", "rank": 2}, fuzzy=True
        )
        assert isinstance(alpha, Document)
        assert alpha.id == "a"
        assert alpha.body == {"title": "alpha beta", "rank": 2}
        await documents.index(id="b", body={"title": "alpha", "rank": 1})
        await documents.index(id="c", body={"title": "beta gamma", "rank": 3})
        generated = await documents.index(body={"title": "delta", "rank": 4})
        assert generated.id and generated.id != "a"

        assert (await documents.get("a")).body == {
            "title": "alpha beta",
            "rank": 2,
        }
        assert [doc.id for doc in await documents.get_many(["c", "a", "b"])] == [
            "a",
            "b",
            "c",
        ]

        fts = await documents.search("alpha")
        assert [row.document.id for row in fts] == ["b", "a"]
        assert all(isinstance(row, ScoredDocument) for row in fts)
        fuzzy = await documents.search("alpa", fuzzy=True)
        assert [row.document.id for row in fuzzy] == ["a"]
        assert fuzzy[0].score == 1.0

        filtered = await documents.search(where=[q().rank > 1], sort={"rank": "DESC"})
        # rank DESC is 4, 3, 2, so the generated rank-4 document comes first.
        # The released 2.5 local API returns the same order for this fixture.
        assert [row.document.id for row in filtered] == [generated.id, "c", "a"]
        assert [row.document.body["rank"] for row in filtered] == [4, 3, 2]
        assert all(row.score is None for row in filtered)

        built = await (
            documents.query()
            .fts("beta")
            .where(q().rank >= 2)
            .sort(rank="ASC")
            .limit(1)
            .offset(1)
        )
        assert [row.document.id for row in built] == ["c"]
        streamed = [row.document.id async for row in documents.query().fts("alpha")]
        assert streamed == ["b", "a"]

        # Random ids with tied ranks must not change the wire's ordering: the
        # remote and native paths read the same rows with the same sort.
        epsilon = await documents.index(body={"title": "epsilon", "rank": 3})
        zeta = await documents.index(body={"title": "zeta", "rank": 2})
        tied = await documents.search(where=[q().rank > 1], sort={"rank": "DESC"})
        assert [row.document.body["rank"] for row in tied] == [4, 3, 3, 2, 2]
        assert {row.document.id for row in tied} == {
            generated.id,
            epsilon.id,
            zeta.id,
            "a",
            "c",
        }

        typed = client.docs("typed", model=_Record)
        indexed = await typed.index(id="r", body=_Record(title="typed", rank=1))
        assert isinstance(indexed.body, _Record)
        assert indexed.body.title == "typed"
        assert isinstance((await typed.get("r")).body, _Record)

        # Same file, second native handle: remote and local reads agree.
        async with AsyncBeaverDB(server.path) as local:
            local_docs = local.docs("docs")
            assert [doc.id for doc in await local_docs.get_many(["a", "b"])] == [
                "a",
                "b",
            ]
            local_fts = await local_docs.search("alpha")
            assert [row.document.id for row in local_fts] == ["b", "a"]
            assert [row.document.id for row in local_fts] == [
                row.document.id for row in fts
            ]
            local_filtered = await local_docs.search(
                where=[q().rank > 1], sort={"rank": "DESC"}
            )
            assert [row.document.id for row in local_filtered] == [
                row.document.id for row in tied
            ]

        await documents.drop("a")
        with pytest.raises(KeyError):
            await documents.get("a")
        assert await documents.count() == 5
        await documents.clear()
        assert await documents.count() == 0
    finally:
        await client.close()


@pytest.mark.asyncio
async def test_remote_vectors_score_params_filters_metadata_and_cross_handle(wire):
    server, base_url = wire
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    vectors = client.vectors("vectors", dim=3, metric="cosine")
    try:
        await vectors.set("a", [1.0, 0.0, 0.0], {"n": 1})
        await vectors.set("b", [0.0, 1.0, 0.0], {"n": 2})
        await vectors.set("c", [0.9, 0.1, 0.0], {"n": 3})
        assert await vectors.count() == 3
        item = await vectors.get("a")
        assert isinstance(item, VectorItem)
        assert item.id == "a"
        assert item.vector == [1.0, 0.0, 0.0]
        assert item.metadata == {"n": 1}
        assert item.score == 0.0

        hits, stats = await vectors.near([1.0, 0.0, 0.0], k=3, exact=True)
        assert all(isinstance(hit, VectorHit) for hit in hits)
        assert [hit.id for hit in hits] == ["a", "c", "b"]
        assert hits[0].distance == 0.0
        assert hits[0].score == 0.0
        assert hits[1].distance > 0.0
        assert hits[1].score > 0.0
        assert hits[1].vector[0] > 0.8
        assert {"exact", "visited", "recall", "saturated", "millis"} <= set(stats)
        assert stats["exact"] is True

        filtered, _ = await vectors.near(
            [1.0, 0.0, 0.0], k=3, filters=[q().n >= 2], exact=True
        )
        assert [hit.id for hit in filtered] == ["c", "b"]
        candidates, _ = await vectors.near(
            [1.0, 0.0, 0.0], k=3, candidate_ids=["a", "c"], exact=True
        )
        assert [hit.id for hit in candidates] == ["a", "c"]
        recalled, recall_stats = await vectors.near([1.0, 0.0, 0.0], k=2, recall=1.0)
        assert len(recalled) == 2
        assert recall_stats["recall"] == 1.0

        typed = client.vectors("typed", model=_Meta, dim=2)
        await typed.set("m", [1.0, 0.0], _Meta(tag="one", n=1))
        assert isinstance((await typed.get("m")).metadata, _Meta)

        async with AsyncBeaverDB(server.path) as local:
            local_vectors = local.vectors("vectors")
            local_item = await local_vectors.get("c")
            assert local_item.vector == item.vector or local_item.vector[0] > 0.8
            local_hits, _ = await local_vectors.near([1.0, 0.0, 0.0], k=3, exact=True)
            assert [hit.id for hit in local_hits] == [hit.id for hit in hits]
            assert [round(hit.distance, 6) for hit in local_hits] == [
                round(hit.distance, 6) for hit in hits
            ]

        with pytest.raises(ValueError, match="holds 3 dimensions"):
            await vectors.set("bad", [1.0, 2.0])
        with pytest.raises(KeyError):
            await vectors.get("missing")
        await vectors.delete("b")
        assert await vectors.count() == 2
        assert [hit.id for hit in (await vectors.near([1.0, 0.0, 0.0], k=3))[0]] == [
            "a",
            "c",
        ]
        await vectors.clear()
        assert await vectors.count() == 0
    finally:
        await client.close()


@pytest.mark.asyncio
async def test_c14_is_system_route_accounting_and_no_fallback(wire):
    server, base_url = wire
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    try:
        local = await AsyncBeaverDB(server.path).connect()
        try:
            for name in (
                "__metadata__",
                "__security__",
                "__beaver_event_registry__",
                "plain",
            ):
                assert client.dict(name).is_system() is local.dict(name).is_system()
        finally:
            await local.close()

        assert client.dict("__metadata__").is_system() is True
        assert client.dict("plain").is_system() is False
        assert not any("is_system" in path for path in server.app.openapi()["paths"])
    finally:
        await client.close()

    # A missing server is a typed connection error, never a local fallback.
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    absent = AsyncBeaverClient(f"http://127.0.0.1:{port}", api_key=API_KEY)
    try:
        with pytest.raises(httpx.ConnectError):
            await absent.dict("x").count()
    finally:
        await absent.close()

    import beaver.client as client_module

    assert not hasattr(client_module, "AsyncBeaverDB")
    assert not hasattr(client_module, "BeaverDB")


@pytest.mark.asyncio
async def test_c14_typed_failures_auth_and_read_only(tmp_path):
    path = tmp_path / "c14-readonly.db"
    async with AsyncBeaverDB(str(path)) as db:
        await db.blob("b").put("k", b"\x00seed\xff", {"n": 1})
        await db.docs("d").index(id="a", body={"title": "alpha", "rank": 1})
        await db.vectors("v", dim=2).set("a", [1.0, 0.0], {"n": 1})

    server = LoopbackServer(path, read_only=True)
    base_url = server.start()
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    anonymous = AsyncBeaverClient(base_url)
    try:
        assert await client.blob("b").get("k") == b"\x00seed\xff"
        assert (await client.docs("d").get("a")).body["rank"] == 1
        assert (await client.vectors("v", dim=2).get("a")).vector == [1.0, 0.0]

        with pytest.raises(BeaverReadOnlyError):
            await client.blob("b").put("k", b"x")
        with pytest.raises(BeaverReadOnlyError):
            await client.blob("b").set("k", b"x")
        with pytest.raises(BeaverReadOnlyError):
            await client.blob("b").delete("k")
        with pytest.raises(BeaverReadOnlyError):
            await client.blob("b").clear()
        with pytest.raises(BeaverReadOnlyError):
            await client.docs("d").index(id="b", body={"title": "beta"})
        with pytest.raises(BeaverReadOnlyError):
            await client.docs("d").drop("a")
        with pytest.raises(BeaverReadOnlyError):
            await client.docs("d").clear()
        with pytest.raises(BeaverReadOnlyError):
            await client.vectors("v", dim=2).set("b", [0.0, 1.0])
        with pytest.raises(BeaverReadOnlyError):
            await client.vectors("v", dim=2).delete("a")
        with pytest.raises(BeaverReadOnlyError):
            await client.vectors("v", dim=2).clear()

        with pytest.raises(PermissionError):
            await anonymous.blob("b").count()
        with pytest.raises(PermissionError):
            await anonymous.docs("d").count()
        with pytest.raises(PermissionError):
            await anonymous.vectors("v", dim=2).count()

        headers = {"Authorization": f"Bearer {API_KEY}"}
        async with httpx.AsyncClient(base_url=base_url) as http:
            response = await http.put(
                "/blobs/b/bad", headers=headers, json={"data": "not base64!!"}
            )
            assert response.status_code == 400
            assert response.json()["error"] == "ValueError"
            response = await http.put(
                "/blobs/b/bad", headers=headers, json={"data": 12}
            )
            assert response.status_code == 400
            assert response.json()["error"] == "ValueError"
            response = await http.post(
                "/docs/d/search",
                headers=headers,
                json={"filters": [{"path": "rank"}]},
            )
            assert response.status_code == 400
            assert response.json()["error"] == "ValueError"
            response = await http.post(
                "/vectors/v/near", headers=headers, json={"query": [1.0]}
            )
            assert response.status_code == 400
            assert response.json()["error"] == "ValueError"
    finally:
        await client.close()
        await anonymous.close()
        server.stop()
