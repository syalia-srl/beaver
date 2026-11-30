# The same email twice

```{python echo=false output=false}
import glob, os

for f in glob.glob("helpdesk.db*"):
    os.remove(f)
```

The desk reads the support mailbox every minute, and a mail server
sometimes delivers the same message twice. Each email has a `Message-ID`
header, so the reader remembers the ids it has turned into tickets and skips
the ones it has seen. A dictionary of ids does that exactly:

```{python continue}
import os

from beaver import BeaverDB

db = BeaverDB("helpdesk.db")
seen = db.dict("seen-ids")

with seen.batched() as batch:
    for n in range(50_000):
        batch[f"<{n}.support@mail.example>"] = True

print("<17.support@mail.example>" in seen, "<new@mail.example>" in seen)
db.close()
print(f"{os.path.getsize('helpdesk.db') / 1e6:.1f} MB for {50_000:,} ids")
```

It grows with every email, forever. A busy shop's mailbox runs to millions of
messages, and the table that only answers "seen it?" becomes the largest one
in the file. The other question the desk asks, how many distinct customers
wrote this month, needs a set of addresses that grows the same way.

## Sketches

`db.sketch(name)` is an approximate set with a fixed size. It answers two
questions: whether an item was added (a Bloom filter), and about how many
distinct items were added (a HyperLogLog). Its size is set by what you ask for
at creation, not by what you add. Beaver stores both structures in one blob in
the same file. In 2.5 the value is a Python `ApproximateSet`; beaver 3.0 moves
the same value into the Rust core and keeps `ApproximateSet` as a thin wrapper
over it, so an old import keeps working.

```{python continue}
os.remove("helpdesk.db")
db = BeaverDB("helpdesk.db")
ids = db.sketch("seen-ids", capacity=1_000_000)

with ids.batched() as batch:
    for n in range(50_000):
        batch.add(f"<{n}.support@mail.example>")

print("<17.support@mail.example>" in ids, "<new@mail.example>" in ids)
print(len(ids), "distinct, approximately")
db.close()
print(f"{os.path.getsize('helpdesk.db') / 1e6:.1f} MB, for up to 1,000,000 ids")
```

The file is the same size at fifty thousand ids and at a million. The price
is the error rate. "Not seen" is always right, and "seen" is wrong for about
1 in 100 items never added, when the sketch is full. The count is off by a
fraction of a percent. For the mailbox that means about one new email in a
hundred mistaken for a duplicate, at a million ids. A desk that cannot
afford that checks the sketch first and the exact record only when the
sketch says "seen", which is rare.

```{python continue}
with BeaverDB("helpdesk.db") as db:
    ids = db.sketch("seen-ids", capacity=1_000_000)
    wrong = sum(f"<other-{n}@mail.example>" in ids for n in range(5_000))
    print(wrong, "false positives in 5,000 ids never added")
```

At fifty thousand ids the sketch is far from full, so the rate measured here
is well under the 1% it guarantees at capacity.

## What a sketch remembers

The capacity and the error rate are fixed when the sketch is created. Opening
it again with other values has to be an error, since the bits would mean
something else. In 2.5 the check is defeated by the manager cache: it keys on
the name alone, so the second `db.sketch()` returns the first sketch and
ignores the arguments (issue #43). Beaver 3.0 compares the options you pass
with the header stored in the blob and refuses a mismatch, naming both sides.

## Two dials, coming in 3.0

The one `error_rate` of 2.5 sets two different things: the false-positive rate
of the filter and the standard error of the count. It also forces every sketch
to carry both structures, so a counter pays for a megabyte of filter bits it
never reads. Beaver 3.0 separates the dials, `membership` and `count`, and
turns off the part you do not name. Naming neither keeps both at 1%. The 2.5
`error_rate` still works as an alias that names both dials at once, so an old
call reads the same as `membership=error_rate, count=error_rate`.

```python
seen = db.sketch("seen-ids", capacity=1_000_000, membership=0.01, count=0.01)
senders = db.sketch("senders", capacity=100_000, count=0.005)
seen_only = db.sketch("seen", capacity=1_000_000, membership=0.01)
```

`senders` is a counter: about 64 KiB of registers and no filter. `seen_only`
is a filter: the same 1.2 MB as the default sketch, with no registers. A
sketch that has no filter cannot answer `contains`, and one that has no
registers cannot answer `count`; the call is an error rather than a guess.
The full sketch at a million ids and 1% is 1,214,581 bytes: 64 of header,
16,384 of registers and 1,198,133 of filter bits.

## From the CLI and over HTTP

The sketch manager is also reachable as `beaver sketch <name> ...` and through
the server under `/sketches/<name>`. The remote client returns a `RemoteSketch`
with the same four calls, and sends the capacity and error rate as query
parameters on every one, so a remote sketch opens with the shape you asked for
instead of the server's defaults. The CLI group takes the same two as options.
A stored sketch with a different shape is refused, not reused.

## When the writes reach the file

An `add` hashes the item, sets bits and increments a counter in memory. The
blob reaches SQLite when a `batched()` block exits, on `flush()`, on close,
and when either limit is crossed: 10,000 pending addends, or one second after
the first one, whichever comes first. Both limits are per sketch. The
one-second limit is checked at the start of every sketch call, not by a timer
thread, so an add that arrives after the second goes into the next window.

```python
seen = db.sketch("seen-ids", capacity=1_000_000, flush_every=10_000)
seen.add("<17@mail.example>")
seen.stats()["pending"]      # addends not yet in the file
seen.flush()                 # one transaction: blob and revision
```

In 3.0 a sketch also joins a transaction. The adds, a `flush` and a `clear`
inside the block go through the session's connection; a rollback puts the
in-memory arena back as it was, so the discarded addends cannot reach the file
on the next write.

A process that adds one item and then idles keeps it in memory until its next
call or its close, and `stats()["pending"]` says so. `flush_every=1` gives
back the 2.5 behaviour of one write per add, at 23 ms an add. Each flush is
one transaction that writes the whole blob and bumps the sketch's revision:
at a million ids the blob is 1.2 MB, so ten thousand addends per flush make a
million adds a hundred commits. Measured through the manager, a million adds
take 2.2 seconds; 2.5 took about 6.4 hours.

## Two processes, one file

Beaver 3.0 keeps one row per sketch in `__beaver_sketch_state__`, with a
revision integer. `contains`, `count` and `stats` read it before answering,
so a sketch written by another process is seen on the next read instead of on
the next reopen. When the revision moved and this process still has pending
addends, the stored blob is merged into the in-memory one instead of
replacing it, so two writers keep both sides of the union. `clear` is the one
exception: it is last-writer-wins.

```python
ids.contains("<17@mail.example>")             # checks the revision
ids.contains_many(recent_ids, cached=True)    # this process is the only writer
```

`cached=True` skips the revision read. It is right for a loop that knows it
is the only writer of the sketch, and it is how 2.5 always behaved.

## Merge

`merge` folds one sketch into another in place: OR over the filter bytes,
maximum per register. Both are the exact union of what the two sketches saw,
up to the error each one already carried, and neither needs the items. The
shapes must agree on registers, bits, probes, hash and encoding; anything
else is refused with both sides named, because a filter built with seven
probes and one built with five do not describe the same bit array.

```python
month = db.sketch("customers-month", capacity=1_000_000, count=0.005)
for day in range(1, 31):
    daily = db.sketch(f"customers-{day:02}", capacity=1_000_000, count=0.005)
    month.merge(daily)
```

The other sketch is flushed first and left readable. A merge of a thousand
daily sketches is a thousand ORs of the same blob, so the cost is linear in
the number of parts and not in the items. A 2.5 sketch cannot take part: the
upgrade moves those rows aside.

## Upgrading a 2.5 file

A sketch keeps no items, so its bits cannot be re-hashed into a new hash
space. Beaver 3.0 therefore does not reinterpret a 2.5 payload. Opening an
old file for writing moves every row whose blob has no `BVSK` header into
`__beaver_sketches_v2__`, reports the name and size of each one, and leaves
the live table empty. The file's `user_version` goes to 3, so a 2.5 release
refuses the file instead of opening it and showing empty sketches. Asking for
one of the moved sketches by name says to run the upgrade. A read-only open
moves nothing and refuses the old row the same way.

The old bits stay in the side table rather than being deleted, so the data is
still there to inspect. They are not a backup of a working sketch: 3.0 will
not answer from them, and the way forward is to build the sketch again from
the items, which the application still has in its tables.

## The program

The mailbox reader: skip what was seen, count the distinct senders.

```{python export=examples/mailbox.py}
from beaver import BeaverDB


def read_mailbox(db: BeaverDB, emails: list[dict]) -> list[str]:
    seen = db.sketch("seen-ids", capacity=1_000_000)
    senders = db.sketch("senders", capacity=100_000)
    new_tickets = []
    for email in emails:
        if email["message_id"] in seen:
            continue
        seen.add(email["message_id"])
        senders.add(email["from"])
        new_tickets.append(email["subject"])
    return new_tickets


def main():
    with BeaverDB("helpdesk.db") as db:
        db.sketch("seen-ids", capacity=1_000_000).clear()
        db.sketch("senders", capacity=100_000).clear()
        inbox = [
            {
                "message_id": "<1@mail.example>",
                "from": "maria@example.com",
                "subject": "Brakes",
            },
            {
                "message_id": "<2@mail.example>",
                "from": "omar@example.com",
                "subject": "Chain",
            },
            {
                "message_id": "<1@mail.example>",
                "from": "maria@example.com",
                "subject": "Brakes",
            },
        ]
        print("new tickets:", read_mailbox(db, inbox))
        print(
            "distinct senders:",
            len(db.sketch("senders", capacity=100_000)),
        )


if __name__ == "__main__":
    main()
```
