The union gate pins 9,155/9,155 executable lines and 1,368/1,368 branch
outcomes across all shared modules, the vector graph and its schema, the sketch
value, manager and schema, the lock manager and schema, the channel manager and
schema and the events manager included. The pin is the measured union of the
native and Node WASM lanes on the automatic-event load-parity sources at
`e88ffd0` on 2026-12-02: native 9,124/9,128 lines and 1,366/1,368 branches,
the WASM lane's additional executable rows, and its coverage of the native
misses. The WASM probe creates, excludes and releases a lock and publishes,
reads, clears and waits on a channel, so both modules are measured on both lanes
rather than only natively. `channel.rs` is 300/300 lines and 28/28 branches,
`channel_schema.rs` is 59/59 and 12/12, and `events.rs` is 128/128 and 6/6,
combined across the lanes.
