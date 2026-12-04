# Remote collection transport (3.0 slice)

This is the third bounded delivery of #125. It serves the 33 operations on the
reviewed 2.5 contract across dictionaries, lists, queues, logs and sketches,
over a real HTTP socket, and nothing else. It links to #125 without closing it.

The first slice (#127) served the eight dictionary operations. The second
(#129) added the eleven list, five queue and five log operations measured from
installed `beaver-db==2.5.0`. This slice adds the four sketch operations. Those
landed on 2.5 main after the 2.5.0 release; installed 2.5.0 has neither the
sketch routes nor a `RemoteSketch` client. #75 recorded the resulting registry
as 33 operations over 29 paths on 2.5 main versus 29 over 25 installed.

| Family | Operations | Installed 2.5.0 |
|---|---|---|
| dict | 8 | yes |
| list | 11 | yes |
| queue | 5 | yes |
| log | 5 | yes (`indexes` route exists) |
| sketch | 4 | no (2.5 main only) |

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

        seen = db.sketch("seen", capacity=100_000)
        await seen.add("member@example.com")
        assert await seen.contains("member@example.com") is True
        assert await seen.count() >= 1

# Blocking facade: connect(url, sync=True) returns BeaverClient.
```

`AsyncBeaverClient(base_url, api_key=...)` and `BeaverClient(base_url,
api_key=...)` are also public. The client never opens a local database and never
falls back to one. `beaver.errors` imports the native extension only to rebuild
the typed exceptions the server sends back.

## Wire surface

The server mounts exactly these 33 operations over 29 paths.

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

### Sketch (4)

| Operation | Method | Path | Arguments |
|---|---|---|---|
| `add` | POST | `/sketches/{name}/item/add` | body `{"item": ...}` |
| `contains` | GET | `/sketches/{name}/item/contains` | query `item` (JSON-encoded) |
| `count` | GET | `/sketches/{name}/count` | none |
| `clear` | POST | `/sketches/{name}/clear` | empty object |

`add` and `clear` answer `null`; `contains` answers a boolean and `count` an
integer estimate. `capacity` and `error_rate` are not operation arguments: they
configure the sketch and travel as JSON-encoded query parameters on every call,
as 2.5 did. The server opens the sketch with those options, so a stored sketch
of another shape is refused by name with `ValueError` instead of being read
with the wrong dials. The four 3.0 remote operations map one-to-one to the 2.5
main decorators (`/item/add`, `/item/contains`, `/count`, `/clear`).

The wire always opens the native sketch with its default `raw` encoding. There
is no `encoding` query parameter in the reviewed 2.5 contract, so a JSON-encoded
sketch is **local-only** and cannot be created or reached through these routes.
A string is hashed as its UTF-8 bytes, without the JSON quotes a 2.5 server
added; a JSON object or array sent to a raw sketch raises `TypeError`. Plain
`bytes` cannot travel in a JSON body or query.

That is a storage difference, not a compatibility claim. Beaver 2.5's server
serialized each item with Python `json.dumps` (or `model_dump_json()` for a
Pydantic model) and hashed those UTF-8 bytes, so a string `member` became
`b'"member"'`. A 3.0 wire sketch hashes `b'member'`. Membership written by a
2.5 server and membership written through this wire do not recognize each
other, and the same item added through each path sets different bits. A 2.5
client can drive these routes, but the 3.0 server hashes the wire value itself;
that makes the client interoperable with this server, not with a 2.5 server's
stored bytes. The archived 2.5 payload itself is preserved and readable; see
the next section for which bytes to pass.

Additions are buffered in the server process and become durable when the
server flushes or closes, as the native manager already specifies; the
roundtrip test closes the server and reads the SQLite row.

#### Sketch item bytes and older payloads

A 3.0 local handle has two item contracts:

- `encoding="raw"` (default) hashes `str` as UTF-8 and `bytes` unchanged.
- `encoding="json"` hashes canonical JSON with sorted keys and compact
  separators, produced by the client before the native call.

A 2.5 archive is a different, explicit contract. Its bare blob stores SHA-1
HyperLogLog registers and MD5 Bloom probes over Python-produced JSON text:
`json.dumps(value)` with its default `", "`/`": "` separators, or
`model_dump_json()` for a Pydantic model. The payload does not record the
original Python value or its type. A 3.0 read-only handle over an upgraded
archive reads the payload with that legacy hash and reports
`stats()["encoding"] == "legacy_json"`; pass the JSON text bytes 2.5 hashed,
for example `b'"member"'` for the string `member` and
`b'{"a": 1, "b": 2}'` for a dict. Requesting `encoding="json"` against a legacy
payload is refused rather than silently treating canonical JSON and 2.5's
`json.dumps` as the same bytes.

A new 3.0 payload has the opposite shape: a 64-byte header records the parts,
capacity, register count, filter bits and probes, encoding, and both requested
rates as float32. The table's `capacity` and `error_rate` columns keep the 2.5
names; for a 3.0 row `error_rate` records only the membership dial (as float32
widened to REAL), and the count dial exists only in the header. A 2.5 row uses
one SQLite REAL (float64) for both dials, and 3.0 rebuilds the legacy geometry
from that float64; narrowing it to float32 first can move a filter bit and was
fixed. Shape matching compares the derived geometry, not the float a caller
passes: a rate that selects the same parts, capacity, register count, filter
bits and probes is the same shape, and a rate that selects different geometry
is refused before a read, add or clear touches the row. Omitted options adopt
the stored shape, and `clear()` resets to that shape rather than to a default.
The original requested rate is not reconstructed from the payload; the row's
column or the 3.0 header is the only record.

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
| JSON item sent to a raw sketch | 400 | `TypeError` | `TypeError` |
| sketch shape differs from the stored one | 400 | `ValueError` | `ValueError` |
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
request, with the same reason the 2.5 source publishes:

| Family | Local-only methods |
|---|---|
| dict | `keys`, `values`, `items`, `dump`, `load`, `batched` |
| list | `dump`, `load`, `batched` |
| queue | `dump`, `load` |
| log | `live`, `dump`, `load`, `batched`, `explain`, `reindex` |
| sketch | `batched` |

They remain available on a local `AsyncBeaverDB`/`BeaverDB` handle. The server
has no raw SQL endpoint and no endpoint that accepts an internal manager or an
arbitrary attribute name. `beaver/api.py` holds the operation tables; the server
calls each operation explicitly and the client calls the same names.

## Compatibility evidence

`tests/test_python_transport.py` starts a real uvicorn server on a loopback
socket and checks all 33 operations, list and queue ordering, empty and timeout
cases, log fields and ordering, sketch membership/count/clear and the native
sketch row, the wire bodies, typed failures, authentication, encrypted secrets,
reserved names, read-only denial, the route set (33 operations over 29 paths)
and the local-only refusals. It also reads the native SQLite tables
independently to prove remote writes reached storage.

The registry is compared verbatim, refusal strings included, against two
interpreter lanes:

- Installed `beaver-db==2.5.0` (`REFERENCE_PYTHON`) measures 29 operations over
  the four families that release shipped.
- The repository's root 2.5 source, still `2.5.0` and the tree #75 measured,
  supplies the 33-operation registry: it adds the four sketch decorators and
  the `batched writes stay in one process` refusal. `probe_transport_registry_25.py
  --source <repo root>` runs under the same 2.5 interpreter, so both lanes use
  real `@expose` / `@local_only` metadata rather than a copy of the table.

When `REFERENCE_PYTHON` names an interpreter with `beaver-db==2.5.0`, the suite
also runs `tests/probe_transport_25.py`: the installed 2.5 `AsyncBeaverClient`
drives the 3.0 server for the released dictionary, list, queue and log subset.
Installed 2.5.0 predates `RemoteSketch`, so sketch parity is measured through
the 3.0 async and sync clients and the two metadata lanes above; the released
2.5 client cannot call a route its own package never shipped.

## Remaining endpoint families

Blob, document, vector, graph, lock, channel, event and CLI transports are not
in this slice. They remain local-only under #125, together with the full
conformance matrix and the async/sync parity checks across every manager. The
umbrella's C14 additions (blob, docs, vectors and `dict.is_system`), its
local-only semantics, the clients for the other managers and the CLI are not
complete.
