from typing import get_type_hints

import pytest

from beaver.indexing import FieldIndex, QueryPlan
from beaver.interfaces import IAsyncBeaverLog, IAsyncLocalBeaverLog, ILocalBeaverLog
from beaver.queries import Filter


@pytest.mark.asyncio
async def test_remote_log_still_satisfies_runtime_protocol():
    pytest.importorskip("httpx")
    from beaver.client import AsyncBeaverClient

    client = AsyncBeaverClient("http://localhost")
    try:
        log = client.log("audit")
        assert isinstance(log, IAsyncBeaverLog)
        assert all(not hasattr(log, name) for name in ("indexes", "explain", "reindex"))
    finally:
        await client.close()


def test_local_log_admin_annotations_are_resolvable():
    for protocol in (IAsyncLocalBeaverLog, ILocalBeaverLog):
        assert get_type_hints(protocol.indexes)["return"] == list[FieldIndex]
        assert get_type_hints(protocol.explain) == {
            "where": list[Filter],
            "return": QueryPlan,
        }
        assert get_type_hints(protocol.reindex)["return"] is int
