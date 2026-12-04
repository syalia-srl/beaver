"""The explicit wire surface shared by the 3.0 server and remote client.

The 2.5 consumers discovered operations by walking ``@expose`` metadata on the
manager classes. The 3.0 transport keeps the released paths in explicit tables
instead: the server mounts exactly these operations and the client calls
exactly these names, so no endpoint can be reached by naming an arbitrary
attribute and the two sides cannot drift silently.

The reviewed 2.5 contract carries 33 operations over 29 paths across five
families: eight dictionary, eleven list, five queue, five log and four sketch.
Installed ``beaver-db==2.5.0`` has the first four (29 operations); the sketch
routes landed on 2.5 main after that release and #75 recorded the 33-operation
registry (dict 8, list 11, queue 5, log 5, sketch 4). The rest of each
manager's surface is local-only and carries the exact reason the 2.5 remote
proxy published.
"""

from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True)
class Operation:
    """One remote operation and how its arguments travel."""

    name: str
    method: str
    path: str
    path_fields: tuple[str, ...] = ()
    body_fields: tuple[str, ...] = ()
    query_fields: tuple[str, ...] = ()
    int_fields: tuple[str, ...] = ()


# Static paths come before ``/{key}`` so a key named ``count`` or ``clear``
# cannot shadow the operation, matching the route order of installed 2.5.
DICT_OPERATIONS: tuple[Operation, ...] = (
    Operation("clear", "POST", "/clear"),
    Operation("count", "GET", "/count"),
    Operation("contains", "GET", "/{key}/contains", path_fields=("key",)),
    Operation("delete", "DELETE", "/{key}", path_fields=("key",)),
    Operation(
        "fetch",
        "GET",
        "/{key}/fetch",
        path_fields=("key",),
        query_fields=("default",),
    ),
    Operation("get", "GET", "/{key}", path_fields=("key",)),
    Operation(
        "pop",
        "POST",
        "/{key}/pop",
        path_fields=("key",),
        body_fields=("default",),
    ),
    Operation(
        "set",
        "PUT",
        "/{key}",
        path_fields=("key",),
        body_fields=("value", "ttl_seconds"),
    ),
)

LIST_OPERATIONS: tuple[Operation, ...] = (
    Operation("clear", "POST", "/clear"),
    Operation("contains", "GET", "/contains", query_fields=("value",)),
    Operation("count", "GET", "/count"),
    Operation(
        "delete",
        "DELETE",
        "/item/{index}",
        path_fields=("index",),
        int_fields=("index",),
    ),
    Operation("deque", "POST", "/deque"),
    Operation(
        "get",
        "GET",
        "/item/{index}",
        path_fields=("index",),
        int_fields=("index",),
    ),
    Operation(
        "insert",
        "POST",
        "/insert/{index}",
        path_fields=("index",),
        body_fields=("value",),
        int_fields=("index",),
    ),
    Operation("pop", "POST", "/pop"),
    Operation("prepend", "POST", "/prepend", body_fields=("value",)),
    Operation("push", "POST", "/push", body_fields=("value",)),
    Operation(
        "set",
        "PUT",
        "/item/{index}",
        path_fields=("index",),
        body_fields=("value",),
        int_fields=("index",),
    ),
)

QUEUE_OPERATIONS: tuple[Operation, ...] = (
    Operation("clear", "POST", "/clear"),
    Operation("count", "GET", "/count"),
    Operation(
        "get",
        "POST",
        "/get",
        body_fields=("block", "timeout"),
    ),
    Operation("peek", "GET", "/peek"),
    Operation("put", "POST", "/put", body_fields=("data", "priority")),
)

LOG_OPERATIONS: tuple[Operation, ...] = (
    Operation("clear", "POST", "/clear"),
    Operation("count", "GET", "/count"),
    Operation("indexes", "GET", "/indexes"),
    Operation("log", "POST", "/log", body_fields=("data", "timestamp")),
    Operation(
        "range",
        "GET",
        "/range",
        query_fields=("start", "end", "limit"),
    ),
)

# The sketch routes keep 2.5 main's "/item/add" and "/item/contains" shapes
# rather than a flat "/add" or "/contains"; a released client builds those
# paths. ``capacity`` and ``error_rate`` configure the manager itself and
# travel as query parameters on every call, so they are not operation fields.
SKETCH_OPERATIONS: tuple[Operation, ...] = (
    Operation("add", "POST", "/item/add", body_fields=("item",)),
    Operation("clear", "POST", "/clear"),
    Operation("contains", "GET", "/item/contains", query_fields=("item",)),
    Operation("count", "GET", "/count"),
)

DICT_BY_NAME: dict[str, Operation] = {op.name: op for op in DICT_OPERATIONS}
LIST_BY_NAME: dict[str, Operation] = {op.name: op for op in LIST_OPERATIONS}
QUEUE_BY_NAME: dict[str, Operation] = {op.name: op for op in QUEUE_OPERATIONS}
LOG_BY_NAME: dict[str, Operation] = {op.name: op for op in LOG_OPERATIONS}
SKETCH_BY_NAME: dict[str, Operation] = {op.name: op for op in SKETCH_OPERATIONS}

# Every other released manager method stays on the local engine. The message is
# the one the remote proxy raises, so a caller learns why instead of receiving a
# plausible empty result or a second local engine. Every string below is the
# exact declaration the matching 2.5 source publishes; the contract test compares
# them verbatim so a reworded refusal fails loudly.
DICT_LOCAL_ONLY: dict[str, str] = {
    "keys": (
        "dict.keys() is only available on local databases "
        "(no streaming on the wire yet)"
    ),
    "values": "dict.values() is only available on local databases",
    "items": "dict.items() is only available on local databases",
    "dump": "dict.dump() is only available on local databases (no chunked transfer yet)",
    "load": "dict.load() is only available on local databases (no chunked transfer yet)",
    "batched": (
        "dict.batched() is only available on local databases "
        "(transactional session cannot cross HTTP)"
    ),
}

LIST_LOCAL_ONLY: dict[str, str] = {
    "batched": (
        "list.batched() is only available on local databases "
        "(transactional session cannot cross HTTP)"
    ),
    "dump": "list.dump() is only available on local databases (no chunked transfer yet)",
    "load": "list.load() is only available on local databases (no chunked transfer yet)",
}

QUEUE_LOCAL_ONLY: dict[str, str] = {
    "dump": "queue.dump() is only available on local databases (no chunked transfer yet)",
    "load": "queue.load() is only available on local databases (no chunked transfer yet)",
}

LOG_LOCAL_ONLY: dict[str, str] = {
    "batched": (
        "log.batched() is only available on local databases "
        "(transactional session cannot cross HTTP)"
    ),
    "dump": "log.dump() is only available on local databases (no chunked transfer yet)",
    "explain": (
        "explain() takes a list of Filter objects, which has no CLI or wire "
        "encoding yet — see issue #44"
    ),
    "live": "log.live() is only available on local databases (infinite stream, no SSE yet)",
    "load": "log.load() is only available on local databases (no chunked transfer yet)",
    "reindex": "reindex() rewrites the local index and is not exposed remotely",
}

# 2.5 main published one local-only declaration for the sketch manager.
SKETCH_LOCAL_ONLY: dict[str, str] = {
    "batched": "batched writes stay in one process",
}
