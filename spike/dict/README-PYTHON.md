# Python dictionary client

Build the wheel from this directory with Python 3.12 or newer and a Rust
toolchain.

```bash
maturin build --locked
python -m pip install target/wheels/beaver_dict_spike-*.whl
```

```python
from io import StringIO

from beaver_spike import AsyncBeaverDB
from pydantic import BaseModel


class Ticket(BaseModel):
    title: str
    rank: int


async def example():
    async with AsyncBeaverDB("tickets.db", connection_timeout=5.0) as db:
        tickets = db.dict("tickets", model=Ticket)
        async with db.transaction(timeout=1.0):
            async with tickets.batched() as batch:
                batch["first"] = Ticket(title="First edition", rank=1)
                batch.set("temporary", Ticket(title="Draft", rank=2), ttl_seconds=30)

        async for key, ticket in tickets.items():
            print(key, ticket.title)

        snapshot = StringIO()
        await tickets.dump(snapshot, format="jsonl")
        snapshot.seek(0)
        await db.dict("archive", model=Ticket).load(snapshot, format="jsonl")
```

Use `db.dict(name, model=None, secret=None)` for both plaintext and encrypted
dictionaries. The first operation on a secret-bearing handle authenticates an
existing namespace or initializes an empty one. Keep the handle for reuse. The
engine protects encrypted namespaces even when a caller only asks for keys or
counts. Encrypted file values interoperate with Beaver 2.5. Their keys, names,
expiration metadata, and dump contents are visible. Supply secrets at runtime.

Missing keys raise `KeyError` from `get` and `delete`. `fetch` and `pop` return
the supplied Python object for a missing key, including an object without a JSON
representation. Invalid inputs raise `TypeError`, `ValueError`, or Pydantic's
`ValidationError`. Credential failures raise `CredentialError`, a
`ValueError` subclass. Lock and lease timeouts raise `TransactionTimeoutError`,
a `TimeoutError` subclass. Finished scopes and closed connections report
`SessionClosedError`.

An explicit transaction belongs to the asyncio task that enters it. A nested
context in the same task shares the root transaction. If the root catches a
nested error and commits, completed nested writes commit with it. Another task
has to acquire its own lease. Cancellation that propagates out of the body rolls
back before the task exits. Commit cancellation cannot undo a commit that has
already started. Use `write=False` for an engine deferred transaction, which may
attempt writes.

The wheel bundles SQLite. Keep other SQLite libraries in separate processes
when they access the same file. A write lock held by Python's standard-library
SQLite connection in the same process was invisible to the bundled SQLite.

Iteration reads up to 64 rows per page in key order. An iterator within a
transaction must stay in its original scope and task. Use a deferred
transaction for an iteration snapshot. Outside a transaction, later pages may
observe intervening writes. Expired records remain visible in counts,
iteration, and dumps until a lookup or deletion removes them.

`dump()` returns the Beaver 2.5 JSON object, including metadata. For file-like
output, use a writable text stream. JSON honors `indent` and JSONL requires a
stream. The client stages a complete engine snapshot before writing to the
caller stream. A sink's own write failure can leave partial output. Imports use
one engine savepoint for `append` upserts or `overwrite` replacement, including
rollback on a malformed final record. Metadata and TTLs are ignored on load.
JSONL uses bounded memory and reads one record at a time. Formatted JSON dumps
and Pydantic JSON loads materialize the document. Import readers are synchronous
and called on a blocking worker. After cancellation, the engine can release its lease once an active read
callback returns.

This wheel uses the `beaver_spike` namespace. It preserves the released
dictionary operation signatures and the transaction context signature.
`AsyncBeaverDB` supports the database path and `connection_timeout` from the
released constructor. Pydantic dictionaries validate and normalize values on
writes and imports as well as reads. Invalid imports roll back atomically.
Reserved namespaces, enabling encryption on populated plaintext dictionaries,
and incompatible schemas are rejected. Events, the synchronous facade, remote
APIs, public manager locks, read-only opens, other SQLite constructor tunables,
and other modalities are outside this slice.

The engine revision used for this slice fails on some JSON objects containing
a literal `$serde_json::private::Number` key. The coordinator's acceptance
fixture reaches this limitation when reading a dictionary written by Beaver 2.5.
