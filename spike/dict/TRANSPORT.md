# Remote collection transport (3.0 slice)

This is the fourth bounded delivery of #125. It serves the 56 operations on
the reviewed 2.5 contract plus the #75 C14 decision across dictionaries, lists,
queues, logs, sketches, blobs, documents and vectors, over a real HTTP socket,
and nothing else. It links to #125 without closing it.

The first slice (#127) served the eight dictionary operations. The second
(#129) added the eleven list, five queue and five log operations measured from
installed `beaver-db==2.5.0`. The third (#131) added the four sketch operations.
Those landed on 2.5 main after the 2.5.0 release; installed 2.5.0 has neither
the sketch routes nor a `RemoteSketch` client. #75 recorded the resulting
registry as 33 operations over 29 paths on 2.5 main versus 29 over 25 installed.
This fourth slice (#132) adds the 23 C14 routes for blob, documents and
vectors. No released 2.5 client builds them, so there is no installed-wheel
counterpart to compare; the wire is tested with the 3.0 async and sync clients
against a second native handle on the same file.

| Family | Operations | Paths | Installed 2.5.0 |
|---|---|---|---|
| dict | 8 | 6 | yes |
| list | 11 | 9 | yes |
| queue | 5 | 5 | yes |
| log | 5 | 5 | yes (`indexes` route exists) |
| sketch | 4 | 4 | no (2.5 main only) |
| blob | 10 | 8 | no (C14, new in 3.0) |
| documents | 7 | 6 | no (C14, new in 3.0) |
| vectors | 6 | 4 | no (C14, new in 3.0) |
| total | 56 | 47 | 29 over 25 on installed 2.5.0 |

The C14 decision settles 31 undecorated 2.5 rows, not 31 routes. This slice
accounts for every one: 23 routes above, six local-only refusals (`blob` and
`documents` `dump`/`load`/`batched`), one `documents.query` builder served by
the `search` route, and `dict.is_system`, a pure local predicate with no route.
Vectors have no local-only row.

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

The server mounts exactly these 56 operations over 47 paths.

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

### Blob (10)

| Operation | Method | Path | Arguments |
|---|---|---|---|
| `clear` | POST | `/blobs/{name}/clear` | empty object |
| `count` | GET | `/blobs/{name}/count` | none |
| `keys` | GET | `/blobs/{name}/keys` | none |
| `items` | GET | `/blobs/{name}/items` | none |
| `contains` | GET | `/blobs/{name}/{key}/contains` | path key |
| `delete` | DELETE | `/blobs/{name}/{key}` | path key |
| `fetch` | GET | `/blobs/{name}/{key}/fetch` | path key |
| `get` | GET | `/blobs/{name}/{key}` | path key |
| `put` | PUT | `/blobs/{name}/{key}` | body `{"data": <base64>, "metadata": ...}` |
| `set` | PUT | `/blobs/{name}/{key}/set` | body `{"data": <base64>}` |

`data` is strict standard base64 with padding, never a lossy text string. The
server rejects anything that is not a base64 string with `ValueError`, so NUL
bytes, byte values above 0x7f and every other byte round-trip exactly. `get`
answers `{"data": <base64>}`, `fetch` answers `{"key", "data", "metadata"}`, and
`items` answers the same `key`/`data` shape as a snapshot list. `keys` and
`items` are the C14 wire form of native iteration; they have no streaming
route. `dump`, `load` and `batched` stay local, as the table below records.

### Documents (7)

| Operation | Method | Path | Arguments |
|---|---|---|---|
| `clear` | POST | `/docs/{name}/clear` | empty object |
| `count` | GET | `/docs/{name}/count` | none |
| `get_many` | POST | `/docs/{name}/get_many` | body `{"ids": [...]}` |
| `index` | POST | `/docs/{name}/index` | body `{"document"?, "id"?, "body"?, "fts", "fuzzy"}` |
| `search` | POST | `/docs/{name}/search` | body `{"query", "on", "fuzzy", "fuzzy_query", "filters", "sort", "limit", "offset"}` |
| `drop` | DELETE | `/docs/{name}/{id}` | path id |
| `get` | GET | `/docs/{name}/{id}` | path id |

`index` returns the stored `Document`; omitting `id` lets the native manager
generate one. `get_many` returns the existing documents in id order, skipping
missing ids. `search` answers `{"document", "score"}` objects; `score` is
`null` for a filter-only query and a number for FTS or fuzzy queries. Filters
are the shared `Filter` JSON objects, never SQL text. `sort` is a list of
`[field, "ASC"|"DESC"]` pairs and uses the same `json_extract` order as the
native builder. Ties keep SQLite's row order, so a remote query and a local
native handle over the same file return the same sequence; the C14 test checks
that with tied ranks and generated random ids. The local `query()` builder is
served by this one `search` route and has no separate path. `dump`, `load` and
`batched` stay local.

### Vectors (6)

| Operation | Method | Path | Arguments |
|---|---|---|---|
| `clear` | POST | `/vectors/{name}/clear` | empty object |
| `count` | GET | `/vectors/{name}/count` | none |
| `near` | POST | `/vectors/{name}/near` | body `{"query", "k", "candidate_ids", "filters", "recall", "exact"}` |
| `delete` | DELETE | `/vectors/{name}/{id}` | path id |
| `get` | GET | `/vectors/{name}/{id}` | path id |
| `set` | PUT | `/vectors/{name}/{id}` | body `{"vector": [...], "metadata": ...}` |

`dim`, `metric` and `exact_bytes` configure the collection and travel as
JSON-encoded query parameters on every call, so the server opens the shape the
caller asked for; a different stored shape is refused by the native manager.
Vectors travel as JSON float arrays and metadata as JSON. `near` answers both
`hits` (id, vector, distance, score, metadata) and the native `stats`
(`exact`, `visited`, `recall`, `saturated`, `millis`), including candidate-id
and filter restrictions. No vector operation is local-only.

### C14 operation accounting

The #75 decision settles 31 undecorated 2.5 rows. Every row has exactly one
disposition: a route, a local-only refusal, the `search` route through the
`query` builder, or the local `is_system` predicate.

| Row | Decision | Wire shape | Test |
|---|---|---|---|
| `dict.is_system` | local predicate | no route; remote answers the native reserved-name predicate | `test_c14_is_system_route_accounting_and_no_fallback` |
| `blob.clear` | wire | `POST /blobs/{name}/clear` | `test_remote_blob_exact_binary_metadata_iteration_and_cross_handle` |
| `blob.count` | wire | `GET /blobs/{name}/count` | same |
| `blob.keys` | wire | `GET /blobs/{name}/keys` | same |
| `blob.items` | wire | `GET /blobs/{name}/items` | same |
| `blob.contains` | wire | `GET /blobs/{name}/{key}/contains` | same |
| `blob.delete` | wire | `DELETE /blobs/{name}/{key}` | same |
| `blob.fetch` | wire | `GET /blobs/{name}/{key}/fetch` | same |
| `blob.get` | wire | `GET /blobs/{name}/{key}` | same |
| `blob.put` | wire | `PUT /blobs/{name}/{key}` | same |
| `blob.set` | wire | `PUT /blobs/{name}/{key}/set` | same |
| `blob.dump` | local-only | `LocalOnlyError`, recorded reason | `test_local_only_methods_refuse_remotely` |
| `blob.load` | local-only | same | same |
| `blob.batched` | local-only | same | same |
| `documents.clear` | wire | `POST /docs/{name}/clear` | `test_remote_documents_filtering_ordering_model_and_cross_handle` |
| `documents.count` | wire | `GET /docs/{name}/count` | same |
| `documents.get_many` | wire | `POST /docs/{name}/get_many` | same |
| `documents.index` | wire | `POST /docs/{name}/index` | same |
| `documents.search` | wire | `POST /docs/{name}/search` | same |
| `documents.drop` | wire | `DELETE /docs/{name}/{id}` | same |
| `documents.get` | wire | `GET /docs/{name}/{id}` | same |
| `documents.query` | builder over `search` | no separate path | same, plus `built`/`streamed` assertions |
| `documents.dump` | local-only | `LocalOnlyError`, recorded reason | `test_local_only_methods_refuse_remotely` |
| `documents.load` | local-only | same | same |
| `documents.batched` | local-only | same | same |
| `vectors.clear` | wire | `POST /vectors/{name}/clear` | `test_remote_vectors_score_params_filters_metadata_and_cross_handle` |
| `vectors.count` | wire | `GET /vectors/{name}/count` | same |
| `vectors.near` | wire | `POST /vectors/{name}/near` | same |
| `vectors.delete` | wire | `DELETE /vectors/{name}/{id}` | same |
| `vectors.get` | wire | `GET /vectors/{name}/{id}` | same |
| `vectors.set` | wire | `PUT /vectors/{name}/{id}` | same |

That is 23 routes, six local-only refusals, one builder row and one local
predicate: 31 rows. The route-set test asserts 56 operations over 47 paths in
the served OpenAPI document and refuses any `is_system` path.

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
| blob data that is not strict base64 | 400 | `ValueError` | `ValueError` |
| vector length differs from the stored dimension | 400 | `ValueError` | `ValueError` |
| missing blob or document | 404 | `KeyError` | `KeyError` |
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
| blob | `dump`, `load`, `batched` |
| documents | `dump`, `load`, `batched` |
| vectors | none |
| graph | `link`, `unlink`, `linked`, `get`, `children`, `parents`, `edges`, `count`, `clear` |
| channel | `publish`, `listen`, `history`, `clear`, `count` |
| lock | `renew`, `clear`, `acquire`, `release` |
| events | `attach`, `detach`, `emit` |

They remain available on a local `AsyncBeaverDB`/`BeaverDB` handle. The server
has no raw SQL endpoint and no endpoint that accepts an internal manager or an
arbitrary attribute name. `beaver/api.py` holds the operation tables; the server
calls each operation explicitly and the client calls the same names.

Decision C2 (21 operations: graph 9, channel 5, lock 4, events 3) is different
from the C14 refusals above: those families have no 2.5 route and no 3.0 route
by decision, but they are public on both remote clients. `AsyncBeaverClient`
and `BeaverClient` therefore expose `graph(name)`, `channel(name)`,
`events(name)` and `lock(name, ...)` factories. Each returns a client-side
manager with the local signatures whose every operation raises
`LocalOnlyError` naming the operation and decision C2; none holds an HTTP
client and none opens a local database. No server route, OpenAPI operation or
CLI command was added for the four families.

## Compatibility evidence

`tests/test_python_transport.py` starts a real uvicorn server on a loopback
socket and checks all 56 operations, list and queue ordering, empty and timeout
cases, log fields and ordering, sketch membership/count/clear and the native
sketch row, blob base64 round-trips for every byte value, document filtering
and ordering, vector distances/scores/parameters/candidate ids/filters, the
wire bodies, typed failures, authentication, encrypted secrets, reserved names,
read-only denial, the route set (56 operations over 47 paths) and the
local-only refusals. The C2 matrix runs the 21 graph/channel/lock/event
operations through both remote clients against the recorded request log,
proves no request reaches the server and no local file appears, then exercises
a remote dict write as the positive control. It also opens a second native
handle on the same file and
proves remote writes reach storage and native reads agree, including the
document sequence with tied ranks and generated random ids.

The C14 families are new in 3.0, so there is no installed 2.5 operation table
or client to compare them with. Their exact accounting is the 31-row table
above, and their wire evidence is the 3.0 async and sync clients against the
native handle. The first five families keep the released metadata comparison,
which is verbatim, refusal strings included, against two interpreter lanes:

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

Graph, lock, channel and event transports and the full conformance matrix are
not in this slice. Decision C2 keeps the four families local-only on the wire,
with public client factories that refuse all 21 operations; the async/sync
parity checks across every manager remain open under #125. The installed
console script covers the 56 wire operations plus local `blob`/`docs`
dump/load; [`CLI.md`](CLI.md) records its matrix, its optional-extra behavior
and its remaining gaps. The C14 slice is complete for blob, documents, vectors
and `dict.is_system`; the six local-only C14 rows are refused with the recorded
reason and never fall back to a local engine. Registry publication, tagging, a
release and a main merge stay out of scope.
