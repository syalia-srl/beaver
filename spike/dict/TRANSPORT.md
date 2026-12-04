# Remote collection transport (3.0 slice)

This is the second bounded delivery of #125. It serves the 29 operations that
installed 2.5 exposed remotely across dictionaries, lists, queues and logs, over
a real HTTP socket, and nothing else. It links to #125 without closing it.

The first slice (#127) served the eight dictionary operations. This slice adds
the eleven list, five queue and five log operations measured from installed
`beaver-db==2.5.0` and recorded by #75.

## Install and run

```bash
python -m pip install 'beaver_db-3.0.0rc1-...whl[remote]'
```

`create_app` takes an already connected native database. Run it with uvicorn
(or any ASGI server) in the same event loop:

```python
import asyncio

import uvicorn

from beaver import AsyncBeaverDB
from beaver.server import create_app


async def main():
    db = await AsyncBeaverDB("app.db").connect()
    config = uvicorn.Config(
        create_app(db, api_key="change-me"),
        host="127.0.0.1",
        port=8000,
        log_level="info",
    )
    try:
        await uvicorn.Server(config).serve()
    finally:
        await db.close()


asyncio.run(main())
```

A client uses the released 2.5 paths:

```python
from beaver import connect

async def example():
    async with connect("http://127.0.0.1:8000", sync=False,
                       api_key="change-me") as db:
        settings = db.dict("settings")
        await settings.set("theme", "dark")
        assert await settings.get("theme") == "dark"

        tasks = db.list("tasks")
        await tasks.push("write")
        await tasks.prepend("read")
        assert [await tasks.get(index) for index in range(2)] == ["read", "write"]

        jobs = db.queue("jobs")
        await jobs.put({"id": 1}, priority=5)
        assert (await jobs.get()).data == {"id": 1}

        audit = db.log("audit")
        await audit.log({"actor": "ada"}, timestamp=1.0)
        assert (await audit.range())[0].data == {"actor": "ada"}

# Blocking facade: connect(url, sync=True) returns BeaverClient.
```

`AsyncBeaverClient(base_url, api_key=...)` and `BeaverClient(base_url,
api_key=...)` are also public. The client never opens a local database and never
falls back to one. `beaver.errors` imports the native extension only to rebuild
the typed exceptions the server sends back.

## Wire surface

The server mounts exactly these 29 operations.

### Dictionary (8)

| Operation | Method | Path | Arguments |
|---|---|---|---|
| `set` | PUT | `/dicts/{name}/{key}` | body `{"value": ..., "ttl_seconds": ...}` |
| `get` | GET | `/dicts/{name}/{key}` | path key |
| `delete` | DELETE | `/dicts/{name}/{key}` | path key |
| `fetch` | GET | `/dicts/{name}/{key}/fetch` | query `default` (JSON-encoded) |
| `pop` | POST | `/dicts/{name}/{key}/pop` | body `{"default": ...}` |
| `count` | GET | `/dicts/{name}/count` | none |
| `contains` | GET | `/dicts/{name}/{key}/contains` | path key |
| `clear` | POST | `/dicts/{name}/clear` | empty object |

`set`, `delete` and `clear` answer `null`; `get`, `fetch` and `pop` answer the
stored JSON value or the supplied default. Query values use 2.5's JSON encoding,
so a string default is `?default="x"` and an integer is `?default=7`.

### List (11)

| Operation | Method | Path | Arguments |
|---|---|---|---|
| `clear` | POST | `/lists/{name}/clear` | empty object |
| `contains` | GET | `/lists/{name}/contains` | query `value` (JSON-encoded) |
| `count` | GET | `/lists/{name}/count` | none |
| `delete` | DELETE | `/lists/{name}/item/{index}` | path index |
| `deque` | POST | `/lists/{name}/deque` | empty object |
| `get` | GET | `/lists/{name}/item/{index}` | path index |
| `insert` | POST | `/lists/{name}/insert/{index}` | path index, body `{"value": ...}` |
| `pop` | POST | `/lists/{name}/pop` | empty object |
| `prepend` | POST | `/lists/{name}/prepend` | body `{"value": ...}` |
| `push` | POST | `/lists/{name}/push` | body `{"value": ...}` |
| `set` | PUT | `/lists/{name}/item/{index}` | path index, body `{"value": ...}` |

Mutating operations answer `null`. `get`, `pop` and `deque` answer the stored
JSON value, or `null` when `pop`/`deque` find the list empty. `get` outside the
list raises `IndexError`. The released client only sends integer indexes; slices
remain local.

### Queue (5)

| Operation | Method | Path | Arguments |
|---|---|---|---|
| `clear` | POST | `/queues/{name}/clear` | empty object |
| `count` | GET | `/queues/{name}/count` | none |
| `get` | POST | `/queues/{name}/get` | body `{"block": ..., "timeout": ...}` |
| `peek` | GET | `/queues/{name}/peek` | none |
| `put` | POST | `/queues/{name}/put` | body `{"data": ..., "priority": ...}` |

`get` and `peek` answer `{"priority": ..., "timestamp": ..., "data": ...}`, or
`null` from `peek` on an empty queue. `get` with `block=false` raises
`IndexError` on an empty queue; a blocking `get` raises `TimeoutError` when its
timeout expires. Ordering is ascending priority, then timestamp, then insertion.

### Log (5)

| Operation | Method | Path | Arguments |
|---|---|---|---|
| `clear` | POST | `/logs/{name}/clear` | empty object |
| `count` | GET | `/logs/{name}/count` | none |
| `indexes` | GET | `/logs/{name}/indexes` | none |
| `log` | POST | `/logs/{name}/log` | body `{"data": ..., "timestamp": ...}` |
| `range` | GET | `/logs/{name}/range` | query `start`, `end`, `limit` (JSON-encoded) |

`range` answers a list of `{"timestamp": ..., "data": ...}` objects in ascending
timestamp order; the bounds are inclusive. `indexes` answers the declared field
manifest as `{"field": ..., "declared": ..., "complete": ..., "rows": ...}`
objects. Installed 2.5 exposed the `indexes` route on the server but did not
implement it on its `RemoteLog` client; 3.0 exposes both.

## Authentication and read-only servers

`api_key` enables `Authorization: Bearer <key>` on every route. An encrypted
dictionary sends its secret in `X-Beaver-Secret`; it never travels in a URL.
The server passes the header to the native manager, so credential checks,
reserved-name refusals and read-only refusals stay in the engine.

## Typed failures

Errors use the 2.5 envelope:

```json
{"error": "KeyError", "message": "missing", "detail": null}
```

| Local failure | HTTP | `error` | 3.0 client raises |
|---|---|---|---|
| missing key | 404 | `KeyError` | `KeyError` |
| invalid value, TTL, index or body | 400 | `ValueError` | `ValueError` |
| list index outside the list | 500 | `IndexError` | `IndexError` |
| nonblocking get from an empty queue | 500 | `IndexError` | `IndexError` |
| blocking queue timeout | 409 | `TimeoutError` | `TimeoutError` |
| wrong/missing dictionary secret | 400 | `ValueError` | `ValueError` |
| reserved native name | 400 | `ValueError` | `ValueError` |
| read-only server write | 403 | `BeaverReadOnlyError` | `BeaverReadOnlyError` |
| missing/wrong bearer token | 401 | `AuthError` | `PermissionError` |
| unregistered server failure | 500 | class name | registered class or `BeaverRemoteError` |

Dictionary credential failures are normalised to `ValueError` because the
native `CredentialError` is a `ValueError` subclass and installed 2.5 clients
only know that name. Installed 2.5 does not register `IndexError`, so its client
reports those two cases as `BeaverRemoteError`; the 3.0 client rebuilds
`IndexError`.

## Local-only refusals

The remote proxies refuse the released local-only declarations before sending a
request, with the same reason installed 2.5 published:

| Family | Local-only methods |
|---|---|
| dict | `keys`, `values`, `items`, `dump`, `load`, `batched` |
| list | `dump`, `load`, `batched` |
| queue | `dump`, `load` |
| log | `live`, `dump`, `load`, `batched`, `explain`, `reindex` |

They remain available on a local `AsyncBeaverDB`/`BeaverDB` handle. The server
has no raw SQL endpoint and no endpoint that accepts an internal manager or an
arbitrary attribute name. `beaver/api.py` holds the operation tables; the server
calls each operation explicitly and the client calls the same names.

## Compatibility evidence

`tests/test_python_transport.py` starts a real uvicorn server on a loopback
socket and checks all 29 operations, list and queue ordering, empty and timeout
cases, log fields and ordering, the wire bodies, typed failures,
authentication, encrypted secrets, reserved names, read-only denial, the route
set and the local-only refusals. It also reads the native SQLite tables
independently to prove remote writes reached storage, and compares the explicit
registry with the `@expose` / `@local_only` metadata of installed 2.5.

When `REFERENCE_PYTHON` names an interpreter with `beaver-db==2.5.0`, the suite
runs `tests/probe_transport_25.py`: the installed 2.5 `AsyncBeaverClient` drives
the 3.0 server for the released dictionary, list, queue and log subset.

## Remaining endpoint families

Blob, document, vector, graph, lock, channel, sketch, event and CLI transports
are not in this slice. They remain local-only under #125, together with the full
conformance matrix and the async/sync parity checks across every manager.
