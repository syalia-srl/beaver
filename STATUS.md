releases a lock. The native plus Node WASM union pin is **9,155/9,155 lines and
1,368/1,368 branches** in `coverage/log_core.sh` and `coverage/README.md`,
measured on the automatic-event load-parity sources at `e88ffd0` on
2026-12-02. The channel slice adds
`channel.rs` **300/300 lines and 28/28 branches** and `channel_schema.rs`
**59/59 lines and 12/12 branches**, on both lanes: the WASM probe publishes,
reads, clears and waits on a channel. The events slice adds `events.rs`
**128/128 lines and 6/6 branches**, including the six atomic load imports. A WASM build can keep a
Automatic mutation events (`@emits` in 2.5) are in the shared core too. The
manager mutates and appends its envelope in the same transaction, so commit
publishes both and rollback publishes neither; no callback runs under the
write lock. The released names, payloads, order and duplicates are reproduced,
including `blob.set`'s `put` then `set` and `list.insert`'s `prepend`/`push`
plus `insert`. Emission is gated on the manager's bus having been opened in
the writing process, as 2.5's `_event_manager is not None` was: no bus means
no row, and another process's listener sees the row only when the writer
opened its bus. The six atomic `load()` imports publish the 2.5 per-item
events in the same transaction: `clear` then the item events for dict, list,
log and blob, item events only for queue and docs, and nothing for a rejected
import or a rollback. `vectors.delete` of a missing id succeeds and publishes
`delete {"id": ...}`, as 2.5 did. The full 72-case matrix matches installed
2.5.0 exactly; [issue 86](issues/86-automatic-mutation-events-in-the-3-0-core.md)
records the matrix, decisions and limits.
