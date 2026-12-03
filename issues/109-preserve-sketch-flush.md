---
number: 109
title: Preserve acknowledged and pending sketch adds during flush
state: open
labels: []
---

Two independently opened 3.0 sketch managers can both acknowledge a flush of
one name, then reopen with only the second manager's adds. The old flush writes
its local snapshot over the current row. A flush dropped before SQLite grants
its writer also loses the pending count and can skip the next retry on a new
sketch. The public Rust API at `1382cc0` and installed wheel at `af9afcc` both
reproduced the losses.

Read the current payload after acquiring the writer and union it with the
pending update. Publish the new arena state only after the commit or savepoint
release. Restore the pending update on transaction rollback and flush it on
Python database close. An archived 2.5 payload must survive a writable upgrade
and a new live sketch of the same name.

The Rust integration suite uses independent database opens and drops a flush
future while a second writer holds the file. The wheel suite coordinates two
OS processes through pipes and checks the exact union across combined,
membership-only and count-only forms in raw and JSON encodings. It also checks
cancelled flush and close, retry, and a real archive produced by Beaver 2.5.
