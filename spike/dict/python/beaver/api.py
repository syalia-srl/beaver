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
registry (dict 8, list 11, queue 5, log 5, sketch 4). The #75 C14 decision adds
23 operations over 18 paths for blob, documents and vectors, for 56 operations
over 47 paths in all. ``dict.is_system`` is C14 too, but it is a pure local
predicate and has no route. Every remaining manager method is local-only and
carries the reason the client raises.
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

# The C14 decision (#75) settles the 31 undecorated 2.5 operations: blob (13),
# documents (11), vectors (6) and dict.is_system (1). Binary data travels as
# strict base64 JSON because the 2.5 wire only carries JSON scalars and arrays;
# vectors travel as float arrays and the native distance/score fields keep
# their types. These paths are new in 3.0, so no released client builds them.
BLOB_OPERATIONS: tuple[Operation, ...] = (
    Operation("clear", "POST", "/clear"),
    Operation("count", "GET", "/count"),
    Operation("keys", "GET", "/keys"),
    Operation("items", "GET", "/items"),
    Operation("contains", "GET", "/{key}/contains", path_fields=("key",)),
    Operation("delete", "DELETE", "/{key}", path_fields=("key",)),
    Operation("fetch", "GET", "/{key}/fetch", path_fields=("key",)),
    Operation("get", "GET", "/{key}", path_fields=("key",)),
    Operation(
        "put",
        "PUT",
        "/{key}",
        path_fields=("key",),
        body_fields=("data", "metadata"),
    ),
    Operation(
        "set",
        "PUT",
        "/{key}/set",
        path_fields=("key",),
        body_fields=("data",),
    ),
)

# ``query`` is a fluent local builder; the client rebuilds it over the one
# ``search`` route, so a query and a direct search share a wire shape. The
# filters and sort order use the same JSON encoding as ``Filter`` and the
# native search, never SQL text.
DOCS_OPERATIONS: tuple[Operation, ...] = (
    Operation("clear", "POST", "/clear"),
    Operation("count", "GET", "/count"),
    Operation("get_many", "POST", "/get_many", body_fields=("ids",)),
    Operation(
        "index",
        "POST",
        "/index",
        body_fields=("document", "id", "body", "fts", "fuzzy"),
    ),
    Operation(
        "search",
        "POST",
        "/search",
        body_fields=(
            "query",
            "on",
            "fuzzy",
            "fuzzy_query",
            "filters",
            "sort",
            "limit",
            "offset",
        ),
    ),
    Operation("drop", "DELETE", "/{id}", path_fields=("id",)),
    Operation("get", "GET", "/{id}", path_fields=("id",)),
)

# ``dim``, ``metric`` and ``exact_bytes`` configure the collection and travel as
# JSON-encoded query parameters on every call, like the sketch shape. ``near``
# answers both the hits and the native search statistics.
VECTOR_OPERATIONS: tuple[Operation, ...] = (
    Operation("clear", "POST", "/clear"),
    Operation("count", "GET", "/count"),
    Operation(
        "near",
        "POST",
        "/near",
        body_fields=(
            "query",
            "k",
            "candidate_ids",
            "filters",
            "recall",
            "exact",
        ),
    ),
    Operation("delete", "DELETE", "/{id}", path_fields=("id",)),
    Operation("get", "GET", "/{id}", path_fields=("id",)),
    Operation(
        "set",
        "PUT",
        "/{id}",
        path_fields=("id",),
        body_fields=("vector", "metadata"),
    ),
)

DICT_BY_NAME: dict[str, Operation] = {op.name: op for op in DICT_OPERATIONS}
LIST_BY_NAME: dict[str, Operation] = {op.name: op for op in LIST_OPERATIONS}
QUEUE_BY_NAME: dict[str, Operation] = {op.name: op for op in QUEUE_OPERATIONS}
LOG_BY_NAME: dict[str, Operation] = {op.name: op for op in LOG_OPERATIONS}
SKETCH_BY_NAME: dict[str, Operation] = {op.name: op for op in SKETCH_OPERATIONS}
BLOB_BY_NAME: dict[str, Operation] = {op.name: op for op in BLOB_OPERATIONS}
DOCS_BY_NAME: dict[str, Operation] = {op.name: op for op in DOCS_OPERATIONS}
VECTOR_BY_NAME: dict[str, Operation] = {op.name: op for op in VECTOR_OPERATIONS}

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

# Blob, document and vector operations that cannot cross the wire. The first is
# the same transactional-session reason the other managers publish; dump/load
# need a file object, which a JSON request cannot carry.
BLOB_LOCAL_ONLY: dict[str, str] = {
    "batched": (
        "blob.batched() is only available on local databases "
        "(transactional session cannot cross HTTP)"
    ),
    "dump": "blob.dump() is only available on local databases (no chunked transfer yet)",
    "load": "blob.load() is only available on local databases (no chunked transfer yet)",
}

DOCS_LOCAL_ONLY: dict[str, str] = {
    "batched": (
        "docs.batched() is only available on local databases "
        "(transactional session cannot cross HTTP)"
    ),
    "dump": "docs.dump() is only available on local databases (no chunked transfer yet)",
    "load": "docs.load() is only available on local databases (no chunked transfer yet)",
}


def _c2_local_only(manager: str, operations: tuple[str, ...]) -> dict[str, str]:
    """Refusal reasons for decision C2: process-local coordination.

    The client still exposes the factory and every operation it did on a local
    handle, so a caller gets a typed refusal that names the operation instead
    of an ``AttributeError``. These four families have no wire route by
    decision, not because a route is missing.
    """
    return {
        operation: (
            f"{manager}.{operation}() is only available on local databases "
            "(process-local coordination, decision C2)"
        )
        for operation in operations
    }


GRAPH_LOCAL_ONLY = _c2_local_only(
    "graph",
    (
        "link",
        "unlink",
        "linked",
        "get",
        "children",
        "parents",
        "edges",
        "count",
        "clear",
    ),
)
CHANNEL_LOCAL_ONLY = _c2_local_only(
    "channel", ("publish", "listen", "history", "clear", "count")
)
LOCK_LOCAL_ONLY = _c2_local_only("lock", ("renew", "clear", "acquire", "release"))
EVENTS_LOCAL_ONLY = _c2_local_only("events", ("attach", "detach", "emit"))

# ``dict.is_system`` is C14 local introspection. The remote proxy answers it
# from the same reserved-name predicate the engine uses; it has no route and is
# not in ``DICT_LOCAL_ONLY`` because it is not refused.
DICT_IS_SYSTEM = "dict.is_system() is local introspection and has no wire route"
