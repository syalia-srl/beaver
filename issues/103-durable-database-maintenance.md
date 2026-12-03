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


## 3.0 publication gate

PR CI builds and retains one wheel with `wheel.sha256` and `source.sha`.
The reusable `.github/workflows/c9-release-candidate.yml` takes the immutable
same-run artifact name, source commit, and wheel hash from the packaging job.
It checks both hashes and the commit, installs the downloaded wheel in a
fresh environment, and returns the tested artifact and hash only on success.
It installs the 2.5 compatibility reference in its own environment.

The 3.0 registry release remains blocked on the packaging workflow. Once the
crate, Python wheel and JS packages have their release names and build jobs,
make that workflow call the reusable C9 job for each wheel it intends to
publish. Point the C9 fixtures at the final Python import name at the same
time. The 3.0 publication jobs must depend on every applicable C9 validation
and any crate/JS gates. The wheel publisher must download only the successful
C9 outputs, verify each tested SHA-256 against the single downloaded wheel,
and publish those files directly with no rebuild or repack. Extend the runner
and interpreter matrix when packaging adds targets beyond the current Linux
CPython 3.12 lane. The spike wheel is CI evidence only. The existing 2.5
release workflow continues to ship the root package.
