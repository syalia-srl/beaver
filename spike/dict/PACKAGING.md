# Beaver 3.0 release-candidate packaging

This directory produces three candidate artifacts beside the published 2.5
package. It never publishes them; the release workflow only builds, validates
and marks a candidate eligible.

## Identities

| Ecosystem | Identity | Why |
|---|---|---|
| Python distribution | `beaver-db` `3.0.0rc1` | PyPI `beaver-db` is this project (2.5.0 published); `beaver` on PyPI belongs to an unrelated project |
| Python import | `beaver` | the released 2.5 import path; `AsyncBeaverDB` and `BeaverDB` both exist |
| Rust crate | `beaver-db` `3.0.0-rc.1`, lib `beaver_db` | crates.io `beaver` is owned by another publisher; `beaver-db` was unclaimed when the candidate was cut |
| npm package | `beaver-db` `3.0.0-rc.1` | npm `beaver` is an unrelated AMQP package; `beaver-db` was unclaimed when the candidate was cut |

The earlier prototype identities (`beaver-dict-spike`, `beaver_spike`,
`beaver_dict` as the public crate name, `@beaver-internal/browser-candidate`)
are gone from the public entry points.

## Build

```bash
# wheel: spike/dict
uv build --wheel --out-dir dist .

# crate: spike/dict
cargo package --locked --allow-dirty
# dist/beaver-db-3.0.0-rc.1.crate

# browser package
rustup target add wasm32-unknown-unknown
cargo build --release --locked --target wasm32-unknown-unknown --lib
wasm-bindgen --target web --out-name beaver_db --out-dir web/pkg \
  "${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release/beaver_db.wasm"
npm pack --ignore-scripts --pack-destination dist ./web
```

The `./` matters: `npm pack web` resolves the unrelated registry package
`web@0.0.2`, while `npm pack ./web` packs this directory's manifest.

## Validation

`tests/rc_wheel_smoke.py` installs the retained wheel in a clean interpreter
and checks the identity, the async and sync APIs, the 2.5 import paths and the
absence of a source-tree or 2.5 storage fallback. `tests/rc_js_install.py`
installs the retained tarball with `npm install`, resolves the package through
its exports and runs a dictionary round trip in Chromium inside a dedicated
module worker.

`scripts/release_candidate.py verify` checks an artifact's SHA-256, its
`source.sha` identity and its platform tag. It reads the crate's identity from
the single top-level `Cargo.toml`'s `[package]` table and the npm identity from
`package/package.json`, never from a nested fixture. `scripts/release_candidate.py
self-test` flips a byte in a copy and expects that check to fail; for the crate
and npm it also repacks the artifact with a nested decoy manifest in front of the
root manifest and expects the root identity to win, then rewrites the root
manifest to the decoy identity and expects rejection.

`tests/test_python_cli.py` runs the installed console script as a subprocess
against a real SQLite file and a real `beaver serve` loopback process with
bearer auth. The same job installs the base wheel, a `[cli]`-only wheel and
`beaver-db==2.5.0` into separate interpreters, so the CLI matrix, the optional
extras and the released grammar are measured against the exact retained bytes.
See [`CLI.md`](CLI.md).

`tests/rc_remote_install.py` takes one mode per public install line (`base`,
`cli`, `remote`, `cli-remote`) and measures only what that line promises: which
imports exist, which commands work, and for the server modes a real uvicorn
socket, `GET /openapi.json` with the right, wrong and missing bearer token, an
authenticated dictionary write and read through the installed client, and a
read of the same file by the base interpreter after the server stops. Every
environment is a fresh venv resolved from the retained wheel with no
constraints file, no `--no-deps` and no overlay.

The release-candidate workflow builds each artifact once, retains it,
validates the exact retained bytes, and only then records eligibility:

* wheel → the reusable C9 workflow (`.github/workflows/c9-release-candidate.yml`)
  downloads the same artifact, verifies `source.sha` and `wheel.sha256`, and
  runs the backup/migration suites against the exact wheel;
* crate → a separate job downloads the `.crate`, re-checks its digest, unpacks
  it outside the checkout and runs its library tests;
* npm → a separate job downloads the `.tgz`, re-checks its digest, installs it
  into a clean project and runs the Chromium worker test.

No job calls a registry. A later publication step must consume these
eligibility outputs; it is deliberately not part of this workflow.

## Platform and ABI limits

* The reviewed #123 artifact is
  `beaver_db-3.0.0rc1-cp312-cp312-linux_x86_64.whl`, built from head
  `34a4b931703b94f2e6f4463acdbeee8503d0ae8e` by
  [run 47257659367](https://github.com/syalia-srl/beaver/actions/runs/47257659367)
  and retained there with SHA-256
  `1f23836b0a40b853c1f64dd106d23355f4897ae0e9d3b4242cf78470863f1363`.
  That digest identifies those historical bytes only. Wheel builds are not
  byte-reproducible, so every later head has its own wheel identity; PR #133
  records the wheel it validated, with its head, run and job, in its own
  evidence. The tag is `cp312-cp312-linux_x86_64` because `pyproject.toml`
  pins `compatibility = "linux"`. It is not manylinux, not Windows, not macOS
  and not abi3. Other interpreters and platforms need their own build and C9
  run.
* On that same #123 artifact, `readelf --version-info
  beaver/_native.cpython-312-x86_64-linux-gnu.so` reports `GLIBC_2.34` as the
  highest symbol version, including the `pthread_create`, `pthread_join`,
  `pthread_key_*`, `pthread_attr_*` and `pthread_setname_np` symbols that glibc
  2.34 moved into libc. A Linux x86_64 host therefore needs glibc 2.34 or newer
  for that artifact. This is an observed symbol floor on the #123 bytes, not a
  manylinux certification and not a claim about every later wheel: the wheel
  keeps the `linux_x86_64` tag, has no `auditwheel` repair step and no vendored
  `.libs` directory, and no claim is made for older glibc, another libc or
  another architecture.
* The native crate links the host SQLite through `rusqlite`; a build needs a C
  compiler and SQLite development headers. The `wasm32-unknown-unknown` target
  bundles SQLite instead and has no native test lane.
* The npm package is browser-only: `AsyncBeaverDB.connect()` refuses anything
  that is not a dedicated module worker, and persistence uses OPFS.

## What this candidate ships behind an extra

The base wheel is still the local database only. `beaver.server` and
`beaver.client` ship beside it, but their FastAPI/httpx stack is the optional
`remote` extra:

```bash
pip install 'beaver_db-...whl[remote]'
```

`remote` installs `fastapi`, `uvicorn` and `httpx`, not `fastapi[standard]`.
The server imports FastAPI, Starlette and httpx; `beaver serve` adds uvicorn.
The `standard` extra's CLI, Jinja2, multipart, email-validator and
OpenTelemetry SDK/exporters have no import in the wheel.

The extra carries one temporary upper bound,
`opentelemetry-api>=1.44.0,<1.46`. FastAPI 0.155 through 0.165.1 calls
`opentelemetry._logs.get_logger()` with positional arguments. Version 1.46.0
moved that module to `opentelemetry.logs` and made every parameter after the
name keyword-only, so the first request raised `TypeError: get_logger() takes 1
positional argument but 3 positional arguments (and 1 keyword-only argument)
were given` and answered 500. 1.45.3 is the last release with the signature
FastAPI calls. Remove the bound when FastAPI requires 1.46;
`tests/rc_otel_control.py` pins both sides of the pair in CI so the reason
survives a later resolver change.

The `beaver.cli` package and the `beaver` console script ship beside it too,
but `typer` is the optional `cli` extra:

```bash
pip install 'beaver_db-...whl[cli]'          # local commands
pip install 'beaver_db-...whl[cli,remote]'   # local commands, serve, --url
```

Without `[cli]` the installed script exits 1 with `No module named 'typer'`.
With `[cli]` and without `[remote]`, local commands work while `--url` exits 1
on the missing client dependency and `serve` exits 1 naming the `remote` extra.
The exact command matrix and those limits are in [`CLI.md`](CLI.md).

The transport surface is the reviewed 2.5 contract plus the #75 C14
decision: `create_app` mounts 56 operations over 47 paths (dict 8, list 11,
queue 5, log 5, sketch 4, blob 10, documents 7, vectors 6) and
`AsyncBeaverClient`/`BeaverClient` call those 56. Installed
`beaver-db==2.5.0` carries 29 of the first five families; the four sketch
routes landed on 2.5 main after that release, and #75 recorded the
33-operation registry. The 23 C14 routes are new in 3.0 and have no installed
2.5 client. The 31 C14 rows comprise those 23 routes, six local-only refusals,
the `documents.query` builder served by `search`, and the local
`dict.is_system` predicate. See [`TRANSPORT.md`](TRANSPORT.md) for the wire
tables, the per-row accounting, invocation and the remaining endpoint
families. `beaver.api` ships the explicit registry and verbatim local-only
reasons; it does not restore the 2.5 `@expose` introspection.

These released 2.5 modules still have no 3.0 implementation here and their
imports still fail:

* `beaver.interfaces` (the `IBeaver*` protocols);
* `beaver.manager`.

`beaver.bridge` **does** ship: it keeps the 2.5 import path and re-exports
`BeaverBridge` from `beaver.sync`, so the blocking facade is available.
`beaver.collections` is not a released 2.5 module at all; `beaver_collections`
was the 1.x table name, split into documents and vectors during migration. Do
not expect a `beaver.collections` import in either 2.5 or 3.0.

The wheel exposes 32 Python files. Twenty-seven import on a base install
(including `bridge`, `api` and the compiled `_native` extension);
`beaver.server` and `beaver.client` import only when `remote` is installed,
and the three `beaver.cli` modules import only when `cli` is installed because
they import `typer`. `beaver.migrate` and `beaver.indexing` exist but expose
the native report and index types, not every 2.5 helper. The manager lifecycle
lives on the managers themselves. The C2 endpoint families and full async/sync
parity remain under #125; the CLI delivery is #136.
