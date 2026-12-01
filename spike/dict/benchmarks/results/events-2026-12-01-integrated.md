# Events on the integrated sources, 2026-12-01

Measured on the `feat/3.0-events-core` head `ab645ec` (the events core merged
with the lifecycle sources) by the opt-in `Core coverage` workflow, release
profile, GitHub-hosted `ubuntu-latest` runner. The raw lines are in
`events-2026-12-01-integrated.jsonl`; every line carries the package, commit,
interpreter, SQLite and platform, and the wheel lines carry the artifact
SHA-256. No host name, user name or database path is recorded.

Wheel under test: `beaver_dict_spike-0.1.0-cp312-cp312-linux_x86_64.whl`,
SHA-256 `a1bb29e0e5ae3cc59071fe0a8785a8a82d053180437c1c3613a440cf59aa2733`,
built from the same checkout and installed in a CPython 3.12 venv.

Workloads:

- `emit_one_bus`: 10,000 (native) or 2,000 (wheel) sequential `emit` calls with
  no listener. Each emit is one committed `__beaver_pubsub_log__` row.
- `emit_and_dispatch`: one live stream, the same number of events published and
  read back.
- `fanout_*`: three native streams or two Python handlers on one bus.

| Boundary | emit/s | dispatch/s | fanout/s |
|---|---:|---:|---:|
| Rust native, release (`events_bench`) | 15,073 | 10,339 | 43,903 |
| 3.0 wheel (`beaver_spike`) | 4,082 | 2,823 | 5,019 |
| 2.5 wheel (`beaver`) | 523 | 585 | 1,102 |
| 3.0 ÷ 2.5 | 7.8× | 4.8× | 4.6× |

Native p50 for one emit was 0.051 ms (p95 0.078 ms). The wheel p50 was 0.230 ms
against 1.903 ms. This is a shared GitHub runner; the absolute rates are higher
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
