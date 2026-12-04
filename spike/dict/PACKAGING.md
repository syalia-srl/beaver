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

* The wheel is `cp312-cp312-linux_x86_64` because `pyproject.toml` pins
  `compatibility = "linux"`. It is not manylinux, not Windows, not macOS and
  not abi3. Other interpreters and platforms need their own build and C9 run.
* The native crate links the host SQLite through `rusqlite`; a build needs a C
  compiler and SQLite development headers. The `wasm32-unknown-unknown` target
  bundles SQLite instead and has no native test lane.
* The npm package is browser-only: `AsyncBeaverDB.connect()` refuses anything
  that is not a dedicated module worker, and persistence uses OPFS.

## What this candidate does not ship

The wheel is the local database only. These 2.5 modules have no 3.0
implementation here and their imports still fail:

* `beaver.server` and `beaver.client` (the HTTP server and remote client);
* `beaver.cli` and the `beaver` console script;
* `beaver.api` (the `@expose` / `@local_only` decorators);
* `beaver.interfaces` (the `IBeaver*` protocols) and `beaver.bridge`;
* `beaver.collections`.

`beaver.migrate` and `beaver.indexing` exist but expose the native report and
index types, not every 2.5 helper. `beaver.manager` is not present; the manager
lifecycle lives on the managers themselves.
