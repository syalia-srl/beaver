"""Contract tests for the 3.0 remote dictionary slice.

These run against the wheel installed in the test interpreter. The server is a
real uvicorn process on a loopback socket, not an in-process ASGI transport, so
the evidence covers the wire as a caller reaches it.
"""

from __future__ import annotations

import asyncio
import io
import json
import os
import sqlite3
import subprocess
import threading
from pathlib import Path

import pytest

pytest.importorskip("fastapi")
httpx = pytest.importorskip("httpx")
uvicorn = pytest.importorskip("uvicorn")

from beaver import AsyncBeaverDB, BeaverReadOnlyError, LocalOnlyError, connect
from beaver.client import AsyncBeaverClient, BeaverClient
from beaver.server import create_app

API_KEY = "transport-contract-key"


class LoopbackServer:
    """A real uvicorn server on its own event loop and loopback port."""

    def __init__(self, path: Path, *, api_key: str | None = API_KEY, read_only=False):
        self.path = Path(path)
        self.api_key = api_key
        self.read_only = read_only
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
            config = uvicorn.Config(
                self.app,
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

        paths = set(server.app.openapi()["paths"])
        assert paths == {
            "/dicts/{name}/clear",
            "/dicts/{name}/count",
            "/dicts/{name}/{key}",
            "/dicts/{name}/{key}/contains",
            "/dicts/{name}/{key}/fetch",
            "/dicts/{name}/{key}/pop",
        }
        operations = sum(
            len([m for m in item if m in {"get", "put", "post", "delete"}])
            for item in server.app.openapi()["paths"].values()
        )
        assert operations == 8
    finally:
        await client.close()


@pytest.mark.asyncio
async def test_sync_facade_and_connect(wire):
    server, base_url = wire
    async_client = connect(base_url, sync=False, api_key=API_KEY)
    assert isinstance(async_client, AsyncBeaverClient)
    try:
        await async_client.dict("async-connect").set("k", 1)
        assert await async_client.dict("async-connect").get("k") == 1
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
    finally:
        client.close()


@pytest.mark.asyncio
async def test_read_only_server_denies_writes(tmp_path):
    path = tmp_path / "readonly.db"
    async with AsyncBeaverDB(str(path)) as db:
        await db.dict("d").set("k", 1)

    server = LoopbackServer(path, read_only=True)
    base_url = server.start()
    client = AsyncBeaverClient(base_url, api_key=API_KEY)
    try:
        remote = client.dict("d")
        assert await remote.get("k") == 1
        with pytest.raises(BeaverReadOnlyError):
            await remote.set("k", 2)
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
