---
number: 118
title: "Complete the browser local document query contract"
state: open
labels: []
---

Refs #75 and #112. First CLIENTES slice, based on `b04ab353f6e65947c37e0bbb387d3e6fd6a4b0fc`.

- Add the public browser document query builder on the existing Rust-backed Worker/OPFS path. Preserve the existing `search()` convenience API and signed pagination.
- Run a common synthetic query matrix against an npm-packed and clean-installed browser candidate in Chromium OPFS, the installed 3.0 Python wheel, released Python 2.5.0, and public Rust.
- Verify browser exception mapping, cancellation and responsiveness, and reopen. Keep the operation inventory and CI source identity accurate.

Production package naming and publishing, Python sync, server, CLI, remote clients, and wider browser parity are separate slices.
