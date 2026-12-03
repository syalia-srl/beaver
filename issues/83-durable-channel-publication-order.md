---
number: 83
title: "channel: order publication and registration across wall-clock rollback"
state: open
labels: []
---

## Contract

A live subscriber takes a committed SQLite snapshot and consumes later retained
inserts in sequence order. The sequence orders rows within each transaction.
Timestamps continue to identify rows in the released schema and sort history.
The event bus uses the same delivery path.

A SQLite trigger allocates a sequence for each compatible insert inside the
writer's transaction. A delete trigger removes the matching entry. A deleted
row is deliverable only if the hub already buffered it. A later insert at the
same timestamp has a new sequence. The released table and user version stay
unchanged. Existing rows need no backfill.

This adds a sequence lookup per registration, an indexed lookup per dispatched
row, and a side-index and SQLite sequence update per insert. A plain rowid
cursor could reuse the last identity after deletion. A wall-clock high-water
would change the timestamps seen by 2.5 and would still rely on external
writers agreeing to follow it.

Ordinary numeric-timestamp INSERT and DELETE through the released table are
supported, including 2.5. In-place updates and changes to triggers, schema, or
sequence state are outside the contract. Released 2.5 listeners still poll by
timestamp. Live delivery has no durable consumer acknowledgement.

## Coordination

PR #102 adds an immediate native registration entry point for its synchronous
Python queue API. Its registration must take the same SQLite boundary and
serialize with the pump. The async startup and the sync facade are developed
on separate branches.
