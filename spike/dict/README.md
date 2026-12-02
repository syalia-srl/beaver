Automatic mutation events (`@emits` in 2.5) now live in the shared manager
paths. A `manager.set(...)` appends its `set` envelope in the same transaction
as the row, so a commit publishes both and a rollback neither; callbacks run
only after the transaction, never under the write lock. The released names,
payloads, order and duplicates are reproduced, including `blob.set`'s `put`
then `set` and `list.insert`'s composed `prepend`/`push` plus `insert`. The
gate is the manager's bus having been opened in the writing process, as 2.5's
`_event_manager is not None` was: no bus, no row. Batch scopes stay silent. The
full matrix and its one measured difference (`vectors.delete` of a missing id
raises in 3.0) are in
[issue 86](../../issues/86-automatic-mutation-events-in-the-3-0-core.md).
