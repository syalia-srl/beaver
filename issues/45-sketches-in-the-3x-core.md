---
number: 45
title: "Sketches in the 3.0 core: two dials, a versioned header, a flush window and merge"
state: open
labels:
- feature
- storage
---

### 1. Summary

`sketch()` is the last modality still written in pure Python. This one moves it
into the Rust core for 3.0: a Bloom filter and a HyperLogLog in one blob, with
separate error targets, a 64-byte header that describes the payload, a flush
window instead of one 1.2 MB write per addend, a revision so a second process
sees what the first wrote, and `merge`.

Design and its measured numbers: [`plans/2026-11-30-sketches-design.html`](../plans/2026-11-30-sketches-design.html).

### 2. Why now

Measured on the shipped 2.5.0: a default sketch is 1.21 MB and every single
`add` reloads and rewrites it, which costs **23.1 ms**. A million addends take
about 6.4 hours. Hashing two different digests per item costs 7.5 µs, and
`len()` recomputes the estimate over 16,384 registers on every call, 3 ms.

Three defects came out of the same reading and are fixed on the way:
`clear()` does not persist (an empty sketch is falsy, so `_save` skips it), a
second `sketch()` on a cached name ignores its arguments (issue #43), and
`contains`/`count` create the row they were asked to read.

### 3. What ships

| Slice | Content |
|---|---|
| 1 | `sketch_format.rs` and `sketch.rs`: the header, the sizing formulas, SHA-256 hashing, both structures, merge, and the coverage suite. |
| 2 | `sketch_schema.rs`, loading, the 3.0 upgrade of a 2.5 file, read-only opens. |
| 3 | The arena, the flush window (10,000 adds or one second), the revision, `clear`. |
| 4 | `stats()` and the merge refusals at the manager level. |
| 5 | `python/sketches.rs` and the manager surface, no numpy. |
| 6 | The guide chapter, `STATUS.md`, the benchmark results and the coverage pin. |
| 7 | The browser binding: `WebSketch` in `src/web.rs`, `db.sketch()` in `web/beaver.js`, and the Chromium test. Landed after the six slices. |

### 4. Constraints

- 3.0 only. No compatibility with 2.5 payloads: the upgrade moves the old table
  aside and the file's `user_version` prevents a 2.5 release from opening it.
- No new crates. `sha2` is already a dependency; the RNG and the bit work are
  ours.
- The Python module imports no numpy.
- The table stays valid, standard SQLite, and every schema guard refuses a
  foreign shape by name.
