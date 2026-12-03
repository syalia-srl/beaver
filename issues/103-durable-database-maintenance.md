---
number: 103
title: "3.0: durable SQLite backup, checkpoint and restore to a new file"
state: open
labels:
- enhancement
---

C9 (#75) requires a checkpointed, writer-free copy or a validated SQLite
snapshot before a read-only 2.5 consumer opens compatible 3.0 data.

Provide native backup and restore with a pinned committed read transaction,
bounded page batches, no-clobber publication and file and directory fsync.
Expose WAL checkpoint mode and SQLite's busy/frame counts through Rust and the
async wheel. Exercise active transactions, security metadata, application tables,
sealed media, cancellation, and read-only 2.5 exchanges in remote CI.
