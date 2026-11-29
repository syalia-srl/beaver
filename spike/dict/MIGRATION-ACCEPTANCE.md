# Acceptance criteria for the Rust port

Correctness and feature completeness take priority for every modality.
Performance evidence is retained; optimization follows the functional port.
The dictionary baseline and the open optimization issue are linked below.

## Per-modality evidence

1. Inventory each published async operation, accepted input, error, persistent
   representation, and transaction behavior. Compare the port with 2.5 and an
   independent state model. Record intentional corrections and compatibility
   limits, including host-specific capabilities.
2. Exercise Rust directly, an installed Python wheel, and JavaScript in an
   actual browser worker. For persistent formats test each ordered pair of
   producers and consumers, including same-client reopen. Use common portable
   inputs and compare exact state to an external oracle. Add release 2.5 as a
   file-format witness. A dump exchanged through JSON is a different test from
   two implementations opening the same SQLite file; label the transport.
3. For native contention use separate OS processes sharing one file, overlap
   operations deliberately, check final values and identities, exercise
   transaction timeout and cancellation, and terminate an active writer
   before verifying recovery from a newly opened connection. In the worker,
   test competing async tasks and reload after termination. Record differences
   between native locking and the browser's exclusive OPFS worker.
4. Target 100% executable-line coverage for each shipped first-party
   implementation and adapter. Collect native Rust, Python, WASM glue and JS
   separately and record branch coverage where the tooling supports it. Show
   the denominator, omissions and uncovered locations. Report whole-port
   coverage separately from slice coverage. Never count an unmeasured target
   as passing or suppress a reachable path to improve the percentage.
5. Publish the tests, commands, packages tested, matrix outcomes and coverage
   figures on rust-core. Stop for review at each modality. A green test run or
   a 100% coverage report alone does not establish correctness.

[Archived release measurements](benchmarks/results/README.md) ·
[Deferred dictionary speed issue](https://github.com/syalia-srl/beaver/issues/58)
