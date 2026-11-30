import httpx
import pytest
from httpx import ASGITransport

from beaver.server import create_app
from beaver.core import AsyncBeaverDB
from beaver.client import AsyncBeaverClient


@pytest.fixture
async def setup(tmp_path):
    db = AsyncBeaverDB(str(tmp_path / "test.db"))
    await db.connect()
    app = create_app(db)
    transport = ASGITransport(app=app, raise_app_exceptions=False)
    client = AsyncBeaverClient.__new__(AsyncBeaverClient)
    client._http = httpx.AsyncClient(transport=transport, base_url="http://test")
    yield db, client
    await client.close()
    await db.close()


@pytest.mark.asyncio
async def test_add_contains_and_count(setup):
    db, client = setup
    seen = client.sketch("seen", capacity=10_000)
    await seen.add("a")
    await seen.add("b")
    assert await seen.contains("a") is True
    assert await seen.contains("z") is False
    assert 1 <= await seen.count() <= 4


@pytest.mark.asyncio
async def test_the_options_travel_with_every_call(setup):
    db, client = setup
    seen = client.sketch("seen", capacity=1_000, error_rate=0.02)
    await seen.add("a")
    cursor = await db.connection.execute(
        "SELECT capacity, error_rate FROM __beaver_sketches__ WHERE name = 'seen'"
    )
    row = await cursor.fetchone()
    assert row["capacity"] == 1_000
    assert abs(row["error_rate"] - 0.02) < 1e-9


@pytest.mark.asyncio
async def test_a_stored_shape_that_differs_is_refused(setup):
    db, client = setup
    await client.sketch("seen", capacity=1_000).add("a")
    with pytest.raises(ValueError, match="Cannot load with requested"):
        await client.sketch("seen", capacity=2_000).contains("a")


@pytest.mark.asyncio
async def test_clear(setup):
    db, client = setup
    seen = client.sketch("seen", capacity=10_000)
    await seen.add("a")
    await seen.clear()
    assert await seen.contains("a") is False
    assert await seen.count() == 0


@pytest.mark.asyncio
async def test_batched_is_local_only(setup):
    db, client = setup
    seen = client.sketch("seen", capacity=10_000)
    with pytest.raises(Exception, match="one process"):
        seen.batched()
