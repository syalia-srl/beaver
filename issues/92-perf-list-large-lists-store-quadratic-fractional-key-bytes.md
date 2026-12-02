---
number: 92
title: "perf(list): large lists store quadratic fractional key bytes"
state: open
labels:
- bug
---

## Problem

A list append stores a fractional base-62 key from `fracdex::between(bound, None)` (`spike/dict/src/list.rs:501-518`). Each append extends the previous key, so both the stored key bytes and the per-append key work grow with list length. Long lists are therefore quadratic in key storage.

Measured on the installed 0.1.0 wheel from run 46889580291 (`beaver_spike.AsyncBeaverDB.list("probe").push()` on a fresh file, SQLite 3.45.1):

| appends | total key bytes | max key chars | elapsed |
|---:|---:|---:|---:|
| 1,000 | 83,834 | 167 | 0.857 s |
| 2,000 | 334,334 | 334 | 1.184 s |
| 4,000 | 1,335,334 | 667 | 2.372 s |
| 8,000 | 5,337,334 | 1,334 | 4.918 s |

Doubling the list quadruples the key bytes: 8x the items stores 63.7x the bytes, and the longest key grows 8x.

## Proposal

- Periodically re-key a list to short, evenly spaced base-62 keys while preserving the lexical order and every item's position. A full re-key is O(n) and can run inside the same transaction as the append that crosses a threshold.
- Keep the on-disk keys valid for the 2.5 reader. If a future compact form is not a plain base-62 fractional key, gate it with a persisted format marker and a reader that understands both forms; an old 2.5 reader must either read the compacted file or refuse it loudly, never return a plausible subset.
- Add a legacy-reader gate test: a compacted list read through installed `beaver-db==2.5.0`, plus a deliberately unknown marker refused by both readers.

## Acceptance

- 8,000 appends store O(n) key bytes (target < 100 KB) and keep insertion order.
- Installed 2.5 reads the compacted list with the same values and order.
- A format marker the reader does not know is refused with a typed error.
- A regression test asserts the key-byte total is linear, not only that the values are correct.

This is a follow-up to the #91 evidence review; no runtime change is included in that evidence PR.


## Design for the native copy migration

The native Rust copy migration (`spike/dict/src/migrate.rs::copy_lists`) used
`fracdex::between(previous, None)` to mint one key per copied row. That is the
same append chain the released engine uses, so a 1.x list of `n` rows wrote
`n(n+1)/2` key characters and the copy time grew with the square of the list
length. The migration knows `n` before it streams the rows, so it can write a
compact run instead.

For `n > 0`, let `w` be the smallest width with `29 * 62^(w-1) >= n`. Row `i`
gets the fixed-width key

```text
base62(2 * 62^(w-1) + 1 + 2*i)   (left-padded with '0' to w characters)
```

This is still a plain base-62 fractional key: both readers order it with a
BINARY `ORDER BY`, no new format, marker or column is introduced, and
`BEAVER_DB_VERSION` does not move. The shape is chosen for later writes:

- All keys have the same length, so none is a prefix of another; every
  adjacent pair has a non-empty interval for `insert`.
- The even values in the same width are unused, leaving immediate room for
  inserts between neighbours.
- The first key starts with a digit of at least `2`. The released 2.5 Python
  `key_between(None, first)` cannot go below a key whose first digit is `0` or
  `1`; from `2` it returns a proper predecessor.
- No key ends in `0`, so the released 2.5 `key_between(left, right)` never hits
  the adjacent-carry case where the upper key is `X...0` and the midpoint
  routine returns a key above the upper bound.
- The last key's first digit stays below `z` (the `29/62` headroom), so the
  released 2.5 `push` finds a key above it.
- Every key is `w` characters, so the stored key bytes are `n*w` with
  `w = O(log n)`; the key work is `O(n log n)`, never quadratic.

The generator runs as a streaming iterator, so the copy holds one batch (500
rows) plus the output database, not the whole list. Batch boundaries remain
observable only through the existing `on_batch` seam: the generated sequence
does not depend on them.

## Scope

This slice fixes the native 1.x -> 2.5 copy migration, the path that made
large-list archives impractical. The released 2.5 engine and the 3.0 runtime
`push`/`prepend`/`insert` paths are unchanged; a runtime append on a list that
was not produced by this migration still follows the released midpoint chain.
Post-migration writes from Rust, installed 2.5 and the 3.0 wheel are covered,
including the exact order.
