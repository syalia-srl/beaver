# Events on the integrated sources, 2026-12-01

Measured on the `feat/3.0-events-core` head `abdf6bf` (the events core merged
with the lifecycle sources) by the opt-in `Core coverage` workflow, release
profile, GitHub-hosted `ubuntu-latest` runner. The raw lines are in
`events-2026-12-01-integrated.jsonl`; every line carries the package, commit,
interpreter, SQLite and platform, and the wheel lines carry the artifact
SHA-256. No host name, user name or database path is recorded.

Wheel under test: `beaver_dict_spike-0.1.0-cp312-cp312-linux_x86_64.whl`,
SHA-256 `47d0203428d9aee11b24ae1ac9cd0cc9cf0bab3858f253a8a4d172fcb5b37017`,
built from the same checkout and installed in a CPython 3.12 venv.

Workloads:

- `emit_one_bus`: 10,000 (native) or 2,000 (wheel) sequential `emit` calls with
  no listener. Each emit is one committed `__beaver_pubsub_log__` row.
- `emit_and_dispatch`: one live stream, the same number of events published and
  read back.
- `fanout_*`: three native streams or two Python handlers on one bus.

| Boundary | emit/s | dispatch/s | fanout/s |
|---|---:|---:|---:|
| Rust native, release (`events_bench`) | 14,558 | 10,175 | 43,533 |
| 3.0 wheel (`beaver_spike`) | 4,160 | 2,871 | 5,516 |
| 2.5 wheel (`beaver`) | 581 | 588 | 1,170 |
| 3.0 ÷ 2.5 | 7.2× | 4.9× | 4.7× |

Native p50 for one emit was 0.059 ms (p95 0.084 ms). The wheel p50 was 0.229 ms
against 1.659 ms. This is a shared GitHub runner; the absolute rates are higher
than the earlier host's run and are not comparable to it. The ratios are the
claim: the 3.0 wheel commits and dispatches events several times faster than
the released 2.5 wheel, and the 2.5 dispatch number includes its 100 ms poll
interval per burst.

Reproduce (the workflow does this automatically):

```bash
cargo run --release --locked --example events_bench -- /tmp/events-bench.db
python benchmarks/events_python.py beaver_spike 0.1.0 /tmp/events-30.db 2000 \
  /path/to/beaver_dict_spike-0.1.0-cp312-cp312-linux_x86_64.whl
python benchmarks/events_python.py beaver 2.5.0 /tmp/events-25.db 2000 \
  /path/to/beaver_db-2.5.0-py3-none-any.whl
```
