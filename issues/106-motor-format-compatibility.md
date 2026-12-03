---
number: 106
title: Beaver motor format compatibility for D11, D15 and D17
state: open
labels: []
---

A writable 2.5 open creates LSH tables even if it writes no vector state.
The motor now reports legacy projection state per collection, including
the projection that 2.5 retained after clearing its buckets.

Use Rust `beaver_dict::recover_real_lists(source, destination)` or Python
`beaver_spike.migrate.recover_real_lists(source, destination)` to recover
a released 2.0 RC file with REAL list keys. Supply an unused destination
path. The call returns the number of converted rows. The copy preserves
application schema and data from one committed SQLite snapshot and keeps
each list in ascending position order. Equal positions in separate lists
are independent. The released compound primary key prevents equal positions
within a list. The 1.x converter orders historical ties by rowid.

Keep the original and verify the copy before replacing anything. A foreign
layout or damaged row raises a typed schema error. Make a SQLite backup,
export with the original application or inspect the rows using SQLite,
and import the verified lists into a fresh database. Use the existing 1.x
migration for 1.x archives.

The installed wheel test reports the actual released 2.5 schema delta
and exercises vector queries in both directions across a round trip.
