"""The manager bus is untyped; an explicit typed bus keeps validation."""

import asyncio

import pytest
from pydantic import BaseModel

from beaver_spike import AsyncBeaverDB


class User(BaseModel):
    name: str


async def wait_until(predicate, timeout=5.0, interval=0.005):
    deadline = asyncio.get_running_loop().time() + timeout
    while asyncio.get_running_loop().time() < deadline:
        if predicate():
            return True
        await asyncio.sleep(interval)
    return predicate()

    name: str


@pytest.mark.asyncio
async def test_typed_manager_receives_untyped_mutation_metadata(tmp_path):
    async with AsyncBeaverDB(tmp_path / "typed-manager.db") as db:
        notes = db.dict("notes", model=User)
        seen = []
        handler = await notes.on("set", lambda event: seen.append(event.payload))
        # The automatic payload is metadata, not the manager's value model.
        await notes.set("alice", User(name="Ana"))
        assert await wait_until(lambda: seen == [{"key": "alice"}])

        # The manager bus is the untyped bus for its topic; a typed bus on the
        # same name is a different object and keeps its validation.
        assert notes.events is db.events("dict:notes")
        assert notes.events is not db.events("dict:notes", model=User)

        audit = db.events("audit", model=User)
        typed = []
        await audit.attach("signup", lambda event: typed.append(event.payload.name))
        await audit.emit("signup", {"name": "Ana"})
        assert await wait_until(lambda: typed == ["Ana"])
        await handler.off()
