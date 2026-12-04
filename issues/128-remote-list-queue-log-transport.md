---
number: 128
title: "3.0: remote list, queue and log transport slice"
state: open
labels:
- enhancement
---

### 1. Summary

Extend the 3.0 remote transport from the merged dictionary slice (#127) to the
release-contract list, queue and log operations that installed Beaver 2.5
exposed remotely. This is the next bounded delivery under #125, not a claim of
full 2.5 consumer parity.

### 2. Measured released surface

Installed `beaver-db==2.5.0` exposes 29 remote operations in all:

| Family | Count | Operations |
|---|---|---|
| dict | 8 | `set`, `get`, `delete`, `fetch`, `pop`, `count`, `contains`, `clear` |
| list | 11 | `clear`, `contains`, `count`, `delete`, `deque`, `get`, `insert`, `pop`, `prepend`, `push`, `set` |
| queue | 5 | `clear`, `count`, `get`, `peek`, `put` |
| log | 5 | `clear`, `count`, `indexes`, `log`, `range` |

The released `@local_only` declarations are list `batched`, `dump`, `load`;
queue `dump`, `load`; log `batched`, `dump`, `explain`, `live`, `load`,
`reindex`. The remote proxies refuse those with the released reasons and never
fall back to a local engine.

### 3. Scope

1. Add explicit list/queue/log operation tables to `beaver.api` beside the dict
   table. No `@expose` introspection and no attribute-name dispatch.
2. Mount the 18 new routes in `beaver.server.create_app`, preserving the 2.5
   paths, methods, JSON body/query encoding, named-tuple result shape, bearer
   auth, read-only and typed-error semantics.
3. Add `RemoteList`, `RemoteQueue`, `RemoteLog` and the async/sync
   `AsyncBeaverClient`/`BeaverClient` factories, plus `connect()` routing.
4. Prove operation-level parity on a real loopback socket and an exact wheel:
   list and queue ordering, empty/default/error cases, log fields and ordering,
   native SQLite interop, route set, and the installed 2.5 client against the
   3.0 service.
5. Update `TRANSPORT.md`, `README-PYTHON.md` and `PACKAGING.md` for the new
   coverage and correct the client wording: it never opens or falls back to a
   local engine, but `beaver.errors` imports the native extension to rebuild
   typed exceptions.

### 4. Out of scope

Blob, document, vector, graph, lock, channel, sketch, event and CLI transports;
registry publication, tag, release or main merge; unrelated packaging changes.

Refs #125, #127, #75.
