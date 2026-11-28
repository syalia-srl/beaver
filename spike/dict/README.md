# Async transactional dictionary spike

Migration work lives on the long-lived `rust-core` branch. Hold code changes to
`main` until the migration decision. This directory is an independent package
so the reference implementation and its released Python import can run beside it.

One Rust crate owns SQLite operations, key identity, JSON values, TTL, batch
savepoints and transaction leases. Native calls use Tokio's blocking pool for
SQLite. PyO3 bridges Rust futures to asyncio. The browser compiles rusqlite
and SQLite into WASM and runs the module in a dedicated worker. An OPFS
sync-access-handle pool persists the database across worker lifetimes.

## Python

```python
from beaver_spike import AsyncBeaverDB

async def example(path):
    async with AsyncBeaverDB(path) as db:
        prefs = db.dict("prefs")
        async with db.transaction():
            await prefs.set("theme", "dark")
            assert await prefs.get("theme") == "dark"
```

## Rust

```rust
let db = beaver_dict::Database::open(path).await?;
let tx = db.transaction().await?;
tx.dict("prefs").set("theme", serde_json::json!("dark"), None).await?;
tx.finish(true).await?;
```

Dropping the last unfinished transaction handle rolls it back. Operations on
the database wait for an active transaction to finish. Use the transaction
handle for calls inside its scope.

## JavaScript

```javascript
import {AsyncBeaverDB} from "./web/beaver.js";

const db = await new AsyncBeaverDB("/example.db").connect();
await db.transaction(async tx => {
    await tx.dict("prefs").set("theme", "dark");
});
await db.close();
```

Import the module from a dedicated worker on a secure origin or localhost.
Use the callback's scoped handle for every operation inside the transaction.
An operation on the outer handle queues behind the transaction. Python
identifies the owning asyncio task and keeps the existing context-manager syntax.

## Reproduce

Run in this directory. The native build requires a C compiler. The WASM build
also requires a Clang installation with the wasm32 backend. Match the
wasm-bindgen CLI to Cargo.lock. The browser test starts its own local HTTP server.

```bash
cargo test --locked
python3.12 -m venv .venv
. .venv/bin/activate
pip install maturin playwright
maturin build --locked -i python
pip install target/wheels/*.whl
python tests/python_contract.py
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130 --locked
CC_wasm32_unknown_unknown=clang cargo build --locked --target wasm32-unknown-unknown
wasm-bindgen --target web --out-dir web/pkg target/wasm32-unknown-unknown/debug/beaver_dict.wasm
playwright install chromium
python tests/browser.py
```

Set CHROMIUM to use an existing Chromium executable. To compare against the
released Python interface, install beaver-db==2.5.0 in a separate environment.
Run the following with REFERENCE_PYTHON set to that environment's interpreter.

```bash
BEAVER_REFERENCE=1 "$REFERENCE_PYTHON" tests/python_contract.py
python tests/exchange.py "$REFERENCE_PYTHON"
```

## Slice 1 engine

See [the binding contract](BINDING-CONTRACT.md) for the Rust API, 2.5 file and
dump compatibility, and responsibilities for the next Python and JavaScript
adapters. The evidence below describes the original spike.

## Evidence and boundaries

The native crate, installed CPython 3.12 wheel, published Python 2.5.0 and
Chromium 159 worker run the same 13 JSON-value cases. Additional tests cover
explicit commit, rollback across dictionary names, failed batches, and
reads queued behind uncommitted writes. Python checks task cancellation,
nested transactions, TTL, iteration and reopen. Chromium reloads the page
and starts another worker after terminating a writer mid-transaction.
The last committed value survives. The exchange test alternates between
2.5.0 and the wheel four times on one file and checks SQLite integrity.

Use disposable plaintext databases. The spike shares the 2.5 dictionary table
layout. Existing encrypted dictionaries, legacy/future schema detection,
Pydantic models, events, dump/load, sync wrappers, remote transport and
additional modalities are outside this experiment. Iteration materializes a
snapshot. Portable values in the tests are finite JSON values with integers
in JavaScript's safe range. The async Rust API and Python bindings use the
same operation implementation as WASM; the native and WASM SQLite builds
use different platform VFS implementations.

Concurrency evidence covers a single database handle, plus recovery after
worker termination. Multiple tabs writing simultaneously, additional browsers,
long-running contention, timeout error equivalence and performance under load
remain open. No public package has been released.
