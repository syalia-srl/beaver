"""Durability level of the installed wheel's connections.

Released Beaver 2.5 opens WAL with ``synchronous=NORMAL`` and only lifts to
``FULL`` when asked. These tests read the level back from the live connection
so a change to either default fails here rather than in a benchmark.
"""

import pytest

from beaver_spike import AsyncBeaverDB

pytestmark = pytest.mark.asyncio


async def test_default_connection_commits_at_normal_durability(tmp_path):
    database = AsyncBeaverDB(str(tmp_path / "normal.db"))
    await database.connect()
    try:
        assert await database.synchronous() == 1
    finally:
        await database.close()


async def test_pragma_synchronous_opt_in_commits_at_full_durability(tmp_path):
    database = AsyncBeaverDB(str(tmp_path / "full.db"), pragma_synchronous=True)
    await database.connect()
    try:
        assert await database.synchronous() == 2
    finally:
        await database.close()
