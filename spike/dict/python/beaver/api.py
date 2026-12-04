"""The explicit wire surface shared by the 3.0 server and remote client.

The 2.5 consumers discovered operations by walking ``@expose`` metadata on the
manager classes. This slice keeps the released dictionary paths in one table
instead: the server mounts exactly these operations and the client calls
exactly these names, so no endpoint can be reached by naming an arbitrary
attribute and the two sides cannot drift silently.

Only the eight dictionary operations the 2.5 server exposed are remote. The
rest of the manager surface is local-only and carries the reason the remote
client refuses it.
"""

from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True)
class DictOperation:
    """One dictionary operation and how its arguments travel."""

    name: str
    method: str
    path: str
    path_fields: tuple[str, ...] = ()
    body_fields: tuple[str, ...] = ()
    query_fields: tuple[str, ...] = ()


# Static paths come before ``/{key}`` so a key named ``count`` or ``clear``
# cannot shadow the operation, matching the route order of installed 2.5.
DICT_OPERATIONS: tuple[DictOperation, ...] = (
    DictOperation("clear", "POST", "/clear"),
    DictOperation("count", "GET", "/count"),
    DictOperation("contains", "GET", "/{key}/contains", path_fields=("key",)),
    DictOperation("delete", "DELETE", "/{key}", path_fields=("key",)),
    DictOperation(
        "fetch",
        "GET",
        "/{key}/fetch",
        path_fields=("key",),
        query_fields=("default",),
    ),
    DictOperation("get", "GET", "/{key}", path_fields=("key",)),
    DictOperation(
        "pop",
        "POST",
        "/{key}/pop",
        path_fields=("key",),
        body_fields=("default",),
    ),
    DictOperation(
        "set",
        "PUT",
        "/{key}",
        path_fields=("key",),
        body_fields=("value", "ttl_seconds"),
    ),
)

DICT_BY_NAME: dict[str, DictOperation] = {op.name: op for op in DICT_OPERATIONS}

# Every other released dictionary method stays on the local engine. The
# message is the one the remote proxy raises, so a caller learns why instead
# of receiving a plausible empty result or a second local engine.
DICT_LOCAL_ONLY: dict[str, str] = {
    "keys": "dict.keys() streams only from a local database",
    "values": "dict.values() streams only from a local database",
    "items": "dict.items() streams only from a local database",
    "dump": "dict.dump() reads the database file only from a local database",
    "load": "dict.load() writes a stream only to a local database",
    "batched": "dict.batched() holds a native transaction and is local only",
}
