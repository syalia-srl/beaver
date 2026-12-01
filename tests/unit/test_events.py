import asyncio
import pytest
from pydantic import BaseModel
from beaver import AsyncBeaverDB, Event

pytestmark = pytest.mark.asyncio


class User(BaseModel):
    name: str
    role: str = "user"


async def wait_until(predicate, timeout=5.0):
    """Poll a condition instead of sleeping for a fixed time."""
    deadline = asyncio.get_running_loop().time() + timeout
    while asyncio.get_running_loop().time() < deadline:
        if predicate():
            return
        await asyncio.sleep(0.005)
    raise AssertionError("condition did not settle")


async def wait_listening(db: AsyncBeaverDB, channel_name: str):
    """Wait until the event bus has registered its channel subscription."""
    engine = await db.pubsub_engine()
    await wait_until(lambda: bool(engine._listeners.get(channel_name)))


async def test_events_attach_emit(async_db_mem: AsyncBeaverDB):
    """Test basic attach and emit flow with both sync and async callbacks."""
    events = async_db_mem.events("auth", model=User)

    received = []

    # 1. Async Callback
    async def on_login_async(event: Event[User]):
        received.append(f"async:{event.payload.name}")

    # 2. Sync Callback
    def on_login_sync(event: Event[User]):
        received.append(f"sync:{event.payload.name}")

    # Attach
    await events.attach("login", on_login_async)
    await events.attach("login", on_login_sync)

    # Wait for listener to start
    await asyncio.sleep(0.1)

    # Emit
    await events.emit("login", User(name="Alice"))

    # Wait for dispatch
    await asyncio.sleep(0.2)

    # Check results (order not guaranteed, but usually predictable here)
    assert len(received) == 2
    assert "async:Alice" in received
    assert "sync:Alice" in received


async def test_events_detach(async_db_mem: AsyncBeaverDB):
    """Test detaching callbacks."""
    events = async_db_mem.events("notifications")

    msgs = []

    async def handler(event: Event):
        msgs.append(event.payload)

    sentinel = []
    await events.attach("sentinel", lambda event: sentinel.append(event.payload))
    handle = await events.attach("ping", handler)
    # The first attach starts the dispatch task; wait for its subscription
    # instead of hoping a fixed sleep covers the race.
    await wait_listening(async_db_mem, events._channel_name)

    # First emit
    await events.emit("ping", "one")
    await wait_until(lambda: msgs == ["one"])

    # Detach
    await handle.off()

    # Second emit, then a sentinel behind it on the same channel. When the
    # sentinel arrives the bus has already passed "two", so its absence is not
    # a race.
    await events.emit("ping", "two")
    await events.emit("sentinel", "done")
    await wait_until(lambda: sentinel == ["done"])

    # Should not receive "two"
    assert msgs == ["one"]


async def test_events_payload_validation(async_db_mem: AsyncBeaverDB):
    """Test that payloads are correctly validated into the Pydantic model."""
    events = async_db_mem.events("validated", model=User)

    validated_users: list[User] = []

    async def user_handler(event: Event[User]):
        validated_users.append(event.payload)

    await events.attach("signup", user_handler)
    await asyncio.sleep(0.1)

    # Emit with correct model
    await events.emit("signup", User(name="Bob"))
    await events.emit("signup", User(name="Charlie"))

    await asyncio.sleep(0.2)

    assert len(validated_users) == 2

    assert validated_users[0].name == "Bob"
    assert validated_users[1].name == "Charlie"


async def test_events_event_metadata(async_db_mem: AsyncBeaverDB):
    """Test that the Event envelope contains correct metadata."""
    events = async_db_mem.events("meta")

    async def handler(event: Event):
        assert event is not None
        assert event.event == "click"
        assert event.payload == "button1"
        assert event.id is not None
        assert event.timestamp > 0

    await events.attach("click", handler)
    await asyncio.sleep(0.1)

    await events.emit("click", "button1")
    await asyncio.sleep(0.1)


async def test_close_stops_listener_tasks(db_path):
    """close() cancels the event dispatch and pub/sub tasks (issue #47)."""
    db = AsyncBeaverDB(db_path)
    await db.connect()
    events = db.events("desk")
    await events.attach("closed", lambda event: None)
    await events.emit("closed", {"ticket": "T-1"})
    owners = db.dict("owners")
    await owners.on("set", lambda event: None)
    await owners.set("T-1", "ana")
    await asyncio.sleep(0.1)

    await db.close()

    pending = [
        t
        for t in asyncio.all_tasks()
        if t is not asyncio.current_task() and not t.done()
    ]
    assert pending == []
