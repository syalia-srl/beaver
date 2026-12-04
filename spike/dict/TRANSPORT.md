# Remote dictionary transport (3.0 slice)

This is the first bounded delivery of #125. It serves the eight dictionary
operations that installed 2.5 exposed remotely, over a real HTTP socket, and
nothing else. It links to #125 without closing it.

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

# Blocking facade: connect(url, sync=True) returns BeaverClient.
```

`AsyncBeaverClient(base_url, api_key=...)` and `BeaverClient(base_url,
api_key=...)` are also public. The client never imports the native engine and
never opens a local database.

## Wire surface

Only these eight operations are mounted:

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

`api_key` enables `Authorization: Bearer <key>` on every route. An encrypted
dictionary sends its secret in `X-Beaver-Secret`; it never travels in a URL.
The server passes the header to the native manager, so credential checks,
reserved-name refusals and read-only refusals stay in the engine.

## Typed failures

Errors use the 2.5 envelope:

```json
{"error": "KeyError", "message": "missing", "detail": null}
```

| Local failure | HTTP | `error` | Client raises |
|---|---|---|---|
| missing key | 404 | `KeyError` | `KeyError` |
| invalid value or TTL | 400 | `ValueError` | `ValueError` |
| wrong/missing dictionary secret | 400 | `ValueError` | `ValueError` |
| reserved native name | 400 | `ValueError` | `ValueError` |
| read-only server write | 403 | `BeaverReadOnlyError` | `BeaverReadOnlyError` |
| missing/wrong bearer token | 401 | `AuthError` | `PermissionError` |
| unregistered server failure | 500 | class name | registered class or `BeaverRemoteError` |

Dictionary credential failures are normalised to `ValueError` because the
native `CredentialError` is a `ValueError` subclass and installed 2.5 clients
only know that name. A 2.5 client therefore still receives a usable typed
failure.

## Local-only refusals

`keys`, `values`, `items`, `dump`, `load` and `batched` are not mounted and the
remote proxy raises `LocalOnlyError` with the reason before sending a request.
They remain available on a local `AsyncBeaverDB`/`BeaverDB` handle.

The server has no raw SQL endpoint and no endpoint that accepts an internal
manager or an arbitrary attribute name. `beaver/api.py` holds the operation
table; the server calls each operation explicitly and the client calls the
same names.

## Compatibility evidence

`tests/test_python_transport.py` starts a real uvicorn server on a loopback
socket and checks all eight operations, the wire bodies, typed failures,
authentication, encrypted secrets, reserved names, read-only denial and the
local-only refusals. It also reads the native SQLite file independently to
prove a remote write reached storage.

When `REFERENCE_PYTHON` names an interpreter with `beaver-db==2.5.0`, the suite
runs `tests/probe_transport_25.py`: the installed 2.5 `AsyncBeaverClient`
drives the 3.0 server for the compatible subset.

## Remaining endpoint families

List, queue, log, blob, document, vector, graph, lock, channel, sketch and
event transports are not in this slice, nor is `beaver.cli`. They remain under
#125, together with the full conformance matrix and the sync/async parity
checks across every manager.
