# Shared core coverage

`whole_core.py` accounts for exactly thirty-three shared Rust modules: `blob`,
`blob_schema`, `channel`, `channel_schema`, `dictionary`, `docs`, `docs_schema`,
`events`, `field_index`, `format`, `fracdex`, `json`, `lib`, `list`,
`list_schema`, `log`, `log_schema`, `graph`, `graph_schema`, `lock`,
`lock_schema`, `operation`, `queue`, `queue_schema`, `security`, `sketch`,
`sketch_db`, `sketch_format`, `sketch_schema`, `legacy_hash`, `vector_graph`, `vectors`
and `vectors_schema`. The Python, Python runtime and web binding
modules and the test-only source modules are out of scope. The optional native
HTTP client (`src/client.rs`, behind the `remote` feature and excluded on
`wasm32`) is native-only: the external packaged-crate consumer exercises it,
not this shared union. `queue_core.sh`
builds the native and Node worker lanes and enforces the exact queue-slice
counters. The five-lane integration adds the two installed Python extensions
and the Chromium worker through `core_manifest.py`.

Run from `spike/dict` with Rust 1.96 and its matching `llvm-tools-preview`,
the `wasm32-unknown-unknown` target, clang with WASM support,
`wasm-bindgen` matching Cargo.lock, Node 22, Python 3, and jq. Set
`BEAVER_REFERENCE_PYTHON` to the Python executable in an isolated environment
with the released Beaver 2.5 installed. The native tests use the configured
SQLite library. For a non-system SQLite, export `SQLITE3_LIB_DIR` and
`LD_LIBRARY_PATH` pointing to it.

Use an existing Cargo cache and target directory. Create a fresh output
directory for each run.

```bash
export CARGO_TARGET_DIR=/path/to/coverage-target
export BEAVER_REFERENCE_PYTHON=/path/to/beaver-2.5/bin/python
output=$(mktemp -d /path/to/evidence/coverage.XXXXXX)
LIST_COVERAGE_DIR="$output/linux" bash coverage/native_core.sh
LIST_COVERAGE_DIR="$output/wasm" bash coverage/wasm_core.sh
python3 coverage/list_rows.py "$output/linux/native.lcov" "$output/wasm/wasm.lcov" \
  --branches "$output/linux/native.json" "$output/wasm/wasm.json" \
  --rows "$output/rows.tsv"
```

The queue slice uses the checked-in gate directly. `coverage/log_core.sh` is
the shared-core gate, not a log-only one: it builds the native and WASM lanes
and enforces the union pin below. To measure the three log sources alone, pass
them to the same collector, or run the native lane by hand as
`LOG-VALIDATION.html` documents:

```bash
LIST_COVERAGE_DIR=/path/to/new/core bash coverage/queue_core.sh
# log slice, native lane only (no gate):
#   instrumented `cargo test --test log --test log_process`, then
#   llvm-cov export over src/log.rs src/field_index.rs src/log_schema.rs
```

The current union gate pins 10,447/10,447 executable lines and 1,568/1,568
branch outcomes across 33 shared modules. The source digests and the native and
Node WASM counters are recorded in
[`channel_coverage.txt`](../../../plans/contract/evidence/channel_coverage.txt).

The earlier read-only-client run pinned 9,935/9,935 executable lines and 1,502/1,502 branch
outcomes across all shared modules, the vector graph and its schema, the sketch
value, manager and schema, the lock manager and schema, the channel manager and
schema and the events manager included. The pin is the measured union of the
native and Node WASM lanes on the read-only clients and coverage sources at
`106a8f11e7ca155d4133f28d4c4a7e9c8181787e` on 2026-12-02: native 9,889/9,892 lines and 1,494/1,496 branches,
the WASM lane's additional executable rows, and its coverage of the native
misses. The native lane exercises the read-only open, its extended-code journal
mapping, the encrypted-dictionary gate, the sketch add, add_many,
merge and clear refusals, a shaped 2.5 archive, and a real 2.5 archive built by
the released wheel. That last fixture reads the legacy sketch through SHA-1
registers and MD5 probes. The WASM probe creates, excludes and releases a lock,
publishes, reads, clears and waits on a channel, and asserts that both read-only
constructors refuse in the browser, so those modules are measured on both lanes
rather than only natively. `lib.rs` is 783/783 lines and 160/160 branches,
`dictionary.rs` is 428/428 and 44/44, `operation.rs` is 102/102 and 24/24,
`sketch.rs` is 258/258 and 44/44, `sketch_db.rs` is 445/445 and 68/68,
`sketch_format.rs` is 240/240 and 82/82, `sketch_schema.rs` is 181/181 and
26/26, `legacy_hash.rs` is 95/95 and 4/4, `channel.rs` is 304/304 and 30/30,
`channel_schema.rs` is 59/59 and 12/12, and `events.rs` is 437/437 and 48/48,
combined across the lanes.
A WASM build can emit a non-dummy coverage record for an
unused inline function while omitting both its counter array and its
`__llvm_prf_names` entry; `llvm-cov` 22.1.2 then refuses the whole object with
`malformed instrumentation profile data: function name is empty`. The head
channel build at `b3a2c27` emitted 3,528 coverage records and had none to drop; the
earlier graph tree at `229b268` had 13 (all in `log.rs`). `wasm_profile.py prune` drops
only records that name neither a counter array nor a profile name before
export, leaves every counted record in place, and the exact union total fails
if a row disappears. `coverage/write_channel_coverage.py` writes
`plans/contract/evidence/channel_coverage.txt` from the manifest, both gate
TSVs and the migration pin, and records the measured commit plus the public run
and job. A later docs-only commit is not the measured source; the source
digests in the file still identify the measured tree. The current
automatic-event load-parity measurement is recorded there; the older owner-policy run is
kept in `plans/contract/evidence/lock_coverage.txt`. Re-roll the pin with
`coverage/log_core.sh` after a slice changes any shared source.
also accepts `--python312 PROFILE OBJECT`, `--python314 PROFILE OBJECT` and
`--browser PROFILE OBJECT` for the five-lane integration; pass the matching
`--lanes` list to `whole_core.py`. If a lane was built in another worktree, add
`--python312-crate PATH`, `--python314-crate PATH` or `--browser-crate PATH`;
the collector byte-compares that worktree's shared sources to the audited
snapshot before accepting the lane.

The Node worker runs a Rust probe against the actual WASM SQLite engine. The
probe calls the public list and queue APIs on a database and on a transaction. The worker
reads the compiler-emitted 64-bit LLVM execution counters after assertions pass.
The collector reconstructs LLVM's textual instrumentation profile. Keep the
unmodified linked WASM object alongside the profile for `llvm-cov`.

`list_rows.py` unions executable LCOV rows for the list changes since
`45062e4`. `whole_core.py` reads a lane manifest, re-exports the measured
objects, verifies every source digest and byte against the audited snapshot,
and unions all executable rows for the thirty-three shared modules. A row counts when
any requested lane records a positive hit. Branch reporting uses the same
source ranges and directions across LLVM instantiations and lanes. Every measured
production row and outcome in scope enters the count. The TSV records a hit as
`1`, a measured miss as `0`, and a lane without a row as `-`. Use reports from
the same source snapshot and Rust toolchain.

## Reusing the WASM profile collector in a binding test

1. Build the instrumented WASM with `--emit-relocs`, following the flags in
   `wasm_core.sh`. Retain the linked WASM before running wasm-bindgen.
2. Run `python3 coverage/wasm_profile.py prepare linked.wasm layout.json --objdump PATH`
   with the matching LLVM objdump. This emits entries of the form
   `[symbol, signature, address, counter_count]`.
3. Run the binding tests in their browser or Node worker. Read the memory of
   each instance once at the end of the run. Follow `wasm_worker.mjs` for the
   capture format. Serialize 64-bit counts as decimal strings.
4. Run `python3 coverage/wasm_profile.py report layout.json counters.json profile.txt`.
   Merge the text with `llvm-profdata merge profile.txt -o wasm.profdata`.
   Export the desired source files with `llvm-cov export` using the original linked
   WASM and the merged profile.

The counter extraction follows the list browser coverage collector and depends
on LLVM's CovMap V3 function record and wasm-ld's counter symbol layout. The
runtime stub only provides the linker symbol on WASM. Profile counts come from
the worker's linear memory.

The instrumented Linux Rust tests measure backup and migration separately.
`src/backup.rs` records **247/262 lines and 25/30 branch outcomes**.
`src/migrate.rs` records **1,044/1,097 lines and 139/176 branch outcomes**.
Both pins check exact hit counts and totals. The evidence records each source
digest. The migration denominator grew with destination and SQLite sidecar
validation, now shared with backup. Windows-specific code is compiled out of
these Linux measurements.

C9 runs the Windows publication tests on NTFS. They exercise case-insensitive
sidecar reservation, no-clobber publication, and live WAL and hard-link
behavior with Windows APIs. C9 also validates the downloaded Linux wheel in
a fresh Python environment after the Linux and Windows Rust jobs pass.
