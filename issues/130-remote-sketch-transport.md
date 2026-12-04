---
number: 130
title: "3.0: remote sketch transport slice"
state: open
labels:
- enhancement
---

### 1. Summary

Complete the released remote collection registry by serving the four sketch
operations that 2.5 main added after the 2.5.0 release. This is the third
bounded delivery under #125, not a claim of full 2.5 consumer parity and not a
closure of the umbrella.

### 2. Measured released surface

The reviewed 2.5 contract carries 33 operations over 29 paths. Installed
`beaver-db==2.5.0` exposes 29 of them (dict 8, list 11, queue 5, log 5); #75
records the remaining four as the sketch manager on 2.5 main:

| Family | Count | Operations |
|---|---|---|
| sketch | 4 | `add`, `contains`, `count`, `clear` |

The 2.5 main decorators mount `add` at `/sketches/{name}/item/add` (POST body
`item`), `contains` at `/sketches/{name}/item/contains` (GET query `item`),
`count` at `/sketches/{name}/count`, and `clear` at
`/sketches/{name}/clear`. The released sketch local-only declaration is
`batched`, with the reason `batched writes stay in one process`.

Installed 2.5.0 has the sketch module but no `@expose` decorators and no
`RemoteSketch` client, so the released client cannot drive a route its own
package never shipped. Sketch parity is therefore measured through the 3.0
async and sync clients and the 2.5 source decorators, while the installed 2.5
client continues to drive the four families it does have.

### 3. Scope

1. Add an explicit `SKETCH_OPERATIONS` table and `SKETCH_LOCAL_ONLY` reasons to
   `beaver.api`, beside the dict/list/queue/log tables. Keep `capacity` and
   `error_rate` as JSON-encoded factory query parameters on every call, as 2.5
   did.
2. Mount the four routes in `beaver.server.create_app` with explicit dispatch
   over the native sketch manager, preserving the 2.5 paths, methods, body and
   query encoding, bearer auth, read-only and typed-error semantics.
3. Add `RemoteSketch` and the async/sync `AsyncBeaverClient`/`BeaverClient`
   `sketch()` factories. The proxy refuses `batched` locally and never falls
   back to a local engine.
4. Correct the dictionary local-only refusal strings to the exact 2.5
   declarations and compare the dictionary table verbatim, like the other
   families.
5. Prove operation-level parity on a real loopback socket and an installed
   wheel: membership, count, clear, native sketch storage, shape mismatch,
   JSON-on-raw `TypeError`, permission denial, read-only denial, the 33/29
   route set and exact registry metadata against installed 2.5.0 and the
   repository's 2.5 source.
6. Set `C9_REFERENCE_PYTHON` in the installed-wheel/evidence CI steps that
   already build a separate 2.5 interpreter, so
   `test_installed_25_compatible_rows_and_sketch_formats` runs instead of
   skipping. Keep the exact-wheel C9 lane unchanged.
7. Update `TRANSPORT.md`, `README-PYTHON.md` and `PACKAGING.md` for the 33
   operations and state which artifact measured what.

### 4. Out of scope

The #125 C14 additions (blob, docs, vectors and `dict.is_system`), the
local-only semantics of the remaining managers, clients for the other managers,
the CLI, registry publication, tag, release or main merge. The umbrella stays
open.

Refs #125, #129, #75.
