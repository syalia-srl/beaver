import {AsyncBeaverDB} from "../web/beaver.js";
import init, {open_db} from "../web/pkg/beaver_dict.js";

let checks = 0;
const eq = (actual, expected) => {
    if (JSON.stringify(actual) !== JSON.stringify(expected)) {
        throw Error(`expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
    }
    checks++;
};
const ok = (condition, message) => {
    if (!condition) throw Error(message);
    checks++;
};
async function rejects(operation, code) {
    try { await operation(); }
    catch (error) {
        if (error.code !== code) throw error;
        checks++;
        return error;
    }
    throw Error(`expected ${code}`);
}
async function rejectsWith(operation, expected) {
    try { await operation(); }
    catch (error) {
        eq(error === expected, true);
        return;
    }
    throw Error("expected injected failure");
}
const all = async iterable => Array.fromAsync(iterable);
const latch = () => Promise.withResolvers();
const sleep = millis => new Promise(resolve => setTimeout(resolve, millis));
const data = items => items.map(item => item.data);

async function contract(db) {
    await rejects(() => db.queue(""), "INVALID_DATA");
    await rejects(() => db.queue("\uD800"), "INVALID_DATA");
    const jobs = db.queue("jobs");
    const other = db.queue("other");
    eq(await jobs.count(), 0);
    eq(await jobs.peek(), undefined);
    await rejects(() => jobs.get({block: false}), "QUEUE_EMPTY");
    // A nonblocking get ignores the timeout, valid or not.
    await rejects(() => jobs.get({block: false, timeoutMs: -5}), "QUEUE_EMPTY");
    await rejects(() => jobs.get({timeoutMs: 0}), "QUEUE_TIMEOUT");
    const started = Date.now();
    await rejects(() => jobs.get({timeoutMs: 40}), "QUEUE_TIMEOUT");
    ok(Date.now() - started >= 25, "a positive queue timeout waits");
    for (const timeoutMs of [-1, 1.5, NaN, Infinity, 2 ** 32, "5"]) {
        await rejects(() => jobs.get({timeoutMs}), "INVALID_DATA");
    }
    for (const block of [null, 1, "no"]) {
        await rejects(() => jobs.get({block}), "INVALID_DATA");
    }
    for (const bad of [undefined, NaN, Infinity, "1", null]) {
        await rejects(() => other.put("value", bad), "INVALID_DATA");
    }
    for (const bad of [undefined, () => 1, 2 ** 53, {n: NaN}, new Date()]) {
        await rejects(() => other.put(bad, 0), "INVALID_DATA");
    }
    eq(await other.count(), 0);

    await jobs.put("low", 1);
    await jobs.put("high", -2);
    await jobs.put("mid", 0);
    await jobs.put("first", -2);
    eq(await jobs.count(), 4);
    eq((await jobs.peek()).data, "high");
    eq(await jobs.count(), 4);
    const ordered = await all(jobs);
    eq(data(ordered), ["high", "first", "mid", "low"]);
    ok(ordered.every(item => Number.isFinite(item.timestamp) && item.timestamp > 0),
        "timestamps are finite Unix seconds");
    ok(ordered[0].timestamp <= ordered[1].timestamp, "equal priorities order by timestamp");
    const head = await jobs.get();
    eq([head.data, head.priority], ["high", -2]);
    eq(await jobs.count(), 3);
    eq((await jobs.get({block: false})).data, "first");

    const ties = db.queue("ties");
    for (const label of ["a", "b", "c"]) await ties.put(label, 1);
    eq(data(await all(ties)), ["a", "b", "c"]);
    const fractions = db.queue("fractions");
    await fractions.put("a", 1.5);
    await fractions.put("b", -2.25);
    await fractions.put("c", 0);
    eq(data(await all(fractions)), ["b", "c", "a"]);

    const duplicates = db.queue("duplicates");
    await duplicates.put(["same"], 0);
    await duplicates.put(["same"], 0);
    eq(await duplicates.count(), 2);
    eq((await duplicates.get()).data, ["same"]);
    eq(await duplicates.count(), 1);

    // A blocking get yields the worker to producers and other users.
    const live = db.queue("live");
    const pending = live.get({timeoutMs: 5000});
    await sleep(30);
    await db.dict("gate").set("alive", true);
    eq(await db.dict("gate").get("alive"), true);
    await live.put("arrived", 0);
    eq((await pending).data, "arrived");
    eq(await live.count(), 0);

    // Two consumers wait for one item; exactly one receives it.
    const race = db.queue("race");
    const first = race.get({timeoutMs: 400});
    const second = race.get({timeoutMs: 120});
    await sleep(10);
    await race.put("only", 0);
    const settled = await Promise.allSettled([first, second]);
    const winners = settled.filter(result => result.status === "fulfilled");
    eq(winners.length, 1);
    eq(winners[0].value.data, "only");
    eq(settled.find(result => result.status === "rejected").reason.code, "QUEUE_TIMEOUT");

    const cancelled = db.queue("cancelled");
    await rejects(() => cancelled.get({signal: AbortSignal.abort()}), "CANCELLED");
    const controller = new AbortController();
    const stopped = cancelled.get({signal: controller.signal});
    setTimeout(() => controller.abort(), 20);
    await rejects(() => stopped, "CANCELLED");
    await cancelled.put("kept", 0);
    eq(await cancelled.count(), 1);
    const preAborted = new AbortController();
    preAborted.abort();
    await rejects(() => cancelled.put("never", 0, {signal: preAborted.signal}), "CANCELLED");
    eq(await cancelled.count(), 1);

    // Cancellation must reach a get waiting for SQLite admission.
    const hold = latch();
    const release = latch();
    const owner = db.transaction(async tx => {
        await tx.queue("admission").put("held", 0);
        hold.resolve();
        await release.promise;
    });
    await hold.promise;
    const waiting = new AbortController();
    const admission = db.queue("admission").get({timeoutMs: 5000, signal: waiting.signal});
    await Promise.resolve();
    waiting.abort();
    await rejects(() => admission, "CANCELLED");
    const deadline = new AbortController();
    await rejects(() => db.queue("admission").get({timeoutMs: 10, signal: deadline.signal}),
        "QUEUE_TIMEOUT");
    release.resolve();
    await owner;
    eq(await db.queue("admission").count(), 1);

    // Scoped waits observe scoped producers and require a finite deadline.
    await db.transaction(async tx => {
        const scoped = tx.queue("scoped");
        await rejects(() => scoped.get({block: false}), "QUEUE_EMPTY");
        await rejects(() => scoped.get(), "INVALID_DATA");
        const arrival = scoped.get({timeoutMs: 500});
        await sleep(20);
        await tx.queue("scoped").put("inside", 0);
        eq((await arrival).data, "inside");
        await scoped.put("left", 1);
    });
    eq(await db.queue("scoped").count(), 1);

    // A canceled scoped call leaves no row and no deletion behind.
    await db.transaction(async tx => {
        const scoped = tx.queue("scoped");
        const abort = new AbortController();
        abort.abort();
        await rejects(() => scoped.put("never", 0, {signal: abort.signal}), "CANCELLED");
        eq(await scoped.count(), 1);
        await rejects(() => scoped.get({block: false, signal: abort.signal}), "CANCELLED");
        eq(await scoped.count(), 1);
    });

    const nested = db.queue("nested");
    let escaped;
    await db.transaction(async tx => {
        await tx.queue("nested").put("root", 0);
        await tx.transaction(async inner => {
            escaped = inner.queue("nested");
            await escaped.put("inner", 1);
        });
        await rejects(() => escaped.put("late", 2), "SESSION_CLOSED");
        await tx.queue("nested").put("root2", 2);
    });
    eq(data(await all(nested)), ["root", "inner", "root2"]);

    const marker = new Error("rollback");
    await rejectsWith(() => db.transaction(async tx => {
        await tx.queue("rollback").put("root", 0);
        await tx.transaction(inner => inner.queue("rollback").put("nested", 1));
        throw marker;
    }), marker);
    eq(await db.queue("rollback").count(), 0);

    // A canceled scoped call followed by a rollback leaves no queue state.
    await rejectsWith(() => db.transaction(async tx => {
        const scoped = tx.queue("cancel-rollback");
        await scoped.put("kept", 0);
        const abort = new AbortController();
        abort.abort();
        await rejects(() => scoped.get({signal: abort.signal}), "CANCELLED");
        throw marker;
    }), marker);
    eq(await db.queue("cancel-rollback").count(), 0);

    await rejects(() => db.transaction(tx => tx.queue("")), "INVALID_DATA");

    const use = db.queue("use");
    await db.transaction(async tx => {
        const scoped = tx.queue("use");
        await scoped.put("a", 0);
        await tx.use(scoped).put("b", 1);
        eq(await tx.use(use).count(), 2);
        await tx.transaction(inner => inner.use(scoped).put("c", 2));
        eq(await tx.use(use).count(), 3);
    });
    eq(data(await all(use)), ["a", "b", "c"]);
    const foreign = await new AsyncBeaverDB(":memory:").connect();
    try {
        await db.transaction(async tx => {
            await rejects(() => tx.use(foreign.queue("use")), "INVALID_DATA");
        });
    } finally { await foreign.close(); }

    // Names are isolated from each other.
    await other.put("separate", 0);
    eq(await jobs.count(), 2);
    eq(await other.count(), 1);
}

async function formats(db) {
    const queue = db.queue("formats");
    const initial = [
        [null, 2],
        ["café", -1.5],
        [{a: [1, false]}, 0],
        [[1, true], 0],
    ];
    for (const [value, priority] of initial) await queue.put(value, priority);
    const expected = ["café", {a: [1, false]}, [1, true], null];
    eq(data(await all(queue)), expected);

    const dump = JSON.parse(await queue.dump());
    eq(dump.metadata.type, "Queue");
    eq(dump.metadata.name, "formats");
    eq(dump.metadata.count, 4);
    eq(Number.isFinite(Date.parse(dump.metadata.dump_date)), true);
    eq(data(dump.items), expected);
    ok(dump.items.every(item => Number.isFinite(item.priority) &&
        Number.isFinite(item.timestamp)), "dump keeps numeric fields");

    const lines = await queue.dump({format: "jsonl"});
    ok(lines.endsWith("\n"), "JSONL has a trailing newline");
    const rows = lines.trimEnd().split("\n").map(line => JSON.parse(line));
    eq(data(rows), expected);

    // Load keeps priorities and ignores imported timestamps.
    const copy = db.queue("copy");
    const stamped = rows.map((row, index) => ({priority: row.priority, timestamp: index, data: row.data}));
    await copy.load(JSON.stringify({metadata: {ignored: 9007199254740991}, items: stamped}));
    const copied = await all(copy);
    eq(data(copied), expected);
    ok(copied.every(item => item.timestamp > 1000), "load assigns fresh timestamps");
    eq(copied.map(item => item.priority), rows.map(row => row.priority));
    await copy.load("\n" + lines + "\n", {format: "jsonl", strategy: "append"});
    eq(await copy.count(), 8);
    eq(data(await all(copy)),
        ["café", "café", {a: [1, false]}, [1, true], {a: [1, false]}, [1, true], null, null]);

    // An empty document is accepted and clears only under overwrite.
    await copy.load("{}", {strategy: "append"});
    eq(await copy.count(), 8);
    await copy.load("{}", {strategy: "overwrite"});
    eq(await copy.count(), 0);
    await copy.load(lines, {format: "jsonl"});

    const before = await all(queue);
    const invalid = [
        ['{"items":[{"priority":0,"data":1}],"items":[]}', {}],
        ['{"items":[{"priority":0,"data":1},{"priority":0,"data":}]}', {}],
        ['{"items":[{"priority":0,"data":9007199254740992}]}', {}],
        ['{"items":[{"priority":9007199254740992,"data":1}]}', {}],
        ['{"items":[{"priority":"high","data":1}]}', {}],
        ['{"items":[{"priority":0}]}', {}],
        ['{"items":[{"priority":0,"data":NaN}]}', {}],
        ['{"items":[{"priority":0,"data":1e999}]}', {}],
        ['2\n{"priority":0,"data":1}\n', {format: "jsonl"}],
        [new Uint8Array([0xff]), {}],
        ['{"items":[]}', {format: "yaml"}],
        ['{"items":[]}', {strategy: "replace"}],
    ];
    for (const [source, options] of invalid) {
        for (const strategy of ["overwrite", "append"]) {
            await rejects(() => queue.load(source, {strategy, ...options}), "INVALID_DATA");
            eq(await all(queue), before);
        }
    }

    const snapshot = queue.values();
    eq((await snapshot.next()).value.data, expected[0]);
    await queue.clear();
    eq((await snapshot.next()).value.data, expected[1]);
    await snapshot.return();
    eq(await queue.count(), 0);
    await queue.load(rows.map(row => JSON.stringify(row)).join("\n") + "\n", {format: "jsonl"});
    const abort = new AbortController();
    const iterator = queue.values({signal: abort.signal});
    eq((await iterator.next()).value.data, expected[0]);
    abort.abort();
    await rejects(() => iterator.next(), "CANCELLED");
    eq(await queue.count(), 4);

    const directory = await navigator.storage.getDirectory();
    const sink = await directory.getFileHandle("queue.jsonl", {create: true});
    await queue.dump({format: "jsonl", sink});
    eq(await (await sink.getFile()).text(), await queue.dump({format: "jsonl"}));
    await rejects(() => queue.dump({format: "yaml"}), "INVALID_DATA");
    await rejects(() => queue.dump({sink: 42}), "INVALID_DATA");
    await rejects(() => queue.load(null), "INVALID_DATA");
}

async function lowLevel() {
    await init();
    const db = await open_db(":memory:", 100, false);
    const never = new Promise(() => {});
    const signal = new AbortController().signal;
    let queue;
    try {
        try { db.queue(""); throw Error("expected empty queue rejection"); }
        catch (error) { eq(error.code, "INVALID_DATA"); }
        queue = db.queue("raw");
        const session = await db.session(true, 100, never, signal);
        const closed = session.queue("raw");
        try {
            try { session.queue(""); throw Error("expected empty scoped queue rejection"); }
            catch (error) { eq(error.code, "INVALID_DATA"); }
        } finally {
            await session.finish(false);
        }
        // A finished root invalidates its scoped queue for every operation.
        await rejects(() => closed.peek(never, signal), "SESSION_CLOSED");
        await rejects(() => closed.count(never, signal), "SESSION_CLOSED");
        await rejects(() => closed.snapshot(never, signal), "SESSION_CLOSED");
        closed.free();
        session.free();
        await rejects(() => queue.put("not json", 0, never, signal), "INVALID_DATA");
        await rejects(() => queue.put("1", NaN, never, signal), "INVALID_DATA");
        await rejects(() => queue.put("1", Infinity, never, signal), "INVALID_DATA");
        eq(await queue.peek(never, signal), undefined);
        eq(await queue.count(never, signal), 0);
        await rejects(() => queue.get(true, -1, never, signal), "INVALID_DATA");
        await rejects(() => queue.get(true, NaN, never, signal), "INVALID_DATA");
        await rejects(() => queue.get(true, 2 ** 32, never, signal), "INVALID_DATA");
        await rejects(() => queue.get(true, 0, never, signal), "QUEUE_TIMEOUT");
        await rejects(() => queue.get(false, undefined, never, signal), "QUEUE_EMPTY");
        await rejects(() => queue.load(Uint8Array.from([0xff]), false, false, never, signal),
            "INVALID_DATA");
        await rejects(() => queue.load(new TextEncoder().encode("9007199254740992"), false,
            false, never, signal), "INVALID_DATA");
        eq(JSON.parse(await queue.snapshot(never, signal)), []);
        await queue.put('"raw"', 3, never, signal);
        const peeked = JSON.parse(await queue.peek(never, signal));
        eq([peeked.priority, peeked.data], [3, "raw"]);
        eq(staticValue(JSON.parse(await queue.get(true, 50, never, signal))), "raw");
        await queue.clear(never, signal);
        eq(await queue.count(never, signal), 0);
        const bytes = await queue.dump(false, never, signal);
        eq(JSON.parse(new TextDecoder().decode(bytes)).metadata.count, 0);
    } finally {
        queue?.free();
        db.free();
    }
}

function staticValue(item) {
    return item.data;
}

async function exchange(db, format, dump, expected) {
    const queue = db.queue("exchange");
    await queue.load(dump, {format});
    eq(data(await all(queue)), expected);
    await queue.put({from: "browser"}, 0.5);
    const output = await queue.dump({format});
    self.postMessage({checks, dump: output});
    return false;
}

self.onmessage = async ({data: message}) => {
    try {
        if (message.phase === "contract") {
            const db = await new AsyncBeaverDB("/queues.db").connect();
            await contract(db);
            await formats(db);
            await db.close();
            await rejects(() => db.queue("closed"), "SESSION_CLOSED");
            await lowLevel();
        } else if (message.phase === "interrupt") {
            const db = await new AsyncBeaverDB("/queues.db").connect();
            await db.queue("durable").put("committed", 0);
            await db.transaction(async tx => {
                await tx.queue("durable").clear();
                await tx.queue("durable").put("uncommitted", 1);
                await tx.dict("durable").set("interrupted", true);
                self.postMessage({checks}); // The harness terminates this writer.
                await new Promise(() => {});
            });
            return;
        } else if (message.phase === "reopen") {
            const db = await new AsyncBeaverDB("/queues.db").connect();
            eq(data(await all(db.queue("durable"))), ["committed"]);
            eq(await db.dict("durable").contains("interrupted"), false);
            eq(await db.queue("use").count(), 3);
            await db.close();
        } else if (message.phase === "pool-blocked") {
            const db = new AsyncBeaverDB("/queues.db");
            await rejects(() => db.connect(), "STORAGE_ERROR");
            await db.close();
        } else if (message.phase === "file-stub") {
            const db = await new AsyncBeaverDB("/file-exchange.db").connect();
            await db.close();
        } else if (message.phase === "file-roundtrip") {
            let db = await new AsyncBeaverDB("/file-exchange.db").connect();
            const records = db.queue("exchange");
            const original = await all(records);
            eq(data(original), message.expected);
            // Decode failures happen before deletion, so the row survives.
            for (const name of ["unsafe", "notjson", "nan-data"]) {
                const bad = db.queue(name);
                await rejects(() => bad.peek(), "INVALID_DATA");
                await rejects(() => bad.get({block: false}), "INVALID_DATA");
                await rejects(() => bad.get({timeoutMs: 100}), "INVALID_DATA");
                eq(await bad.count(), 1);
                await db.transaction(async tx => {
                    await rejects(() => tx.queue(name).get({block: false}), "INVALID_DATA");
                    eq(await tx.queue(name).count(), 1);
                });
            }
            await rejects(() => Array.fromAsync(db.queue("unsafe")), "INVALID_DATA");
            await rejects(() => db.queue("notjson").dump(), "INVALID_DATA");
            await rejects(() => db.queue("unsafe").dump(), "INVALID_DATA");
            for (const strategy of ["overwrite", "append"]) {
                await rejects(() => records.load(
                    '{"items":[{"priority":0,"data":"dup"},{"priority":1,"data":"dup"}]}',
                    {strategy}), "STORAGE_ERROR");
                eq(await all(records), original);
            }
            await records.put({from: "browser"}, 0.5);

            // Nonfinite SQLite fields cannot enter portable JSON. The whole
            // item is converted before the engine deletes the row, so every
            // rejected get leaves the queue unchanged. One queue isolates the
            // timestamp operands, which only run when priority is finite.
            const failQueue = async (name, count) => {
                const handle = db.queue(name);
                await rejects(() => handle.peek(), "INVALID_DATA");
                await rejects(() => handle.get({block: false}), "INVALID_DATA");
                await rejects(() => handle.get({timeoutMs: 100}), "INVALID_DATA");
                eq(await handle.count(), count);
                await db.transaction(async tx => {
                    const scoped = tx.queue(name);
                    await rejects(() => scoped.peek(), "INVALID_DATA");
                    await rejects(() => scoped.get({block: false}), "INVALID_DATA");
                    eq(await scoped.count(), count);
                });
                eq(await handle.count(), count);
            };
            for (const [name, count] of [["fields", 4], ["stamps", 2]]) {
                await failQueue(name, count);
            }

            // An ordinary dequeue still succeeds beside the rejected rows.
            const after = db.queue("after-fields");
            await after.put("direct", 0);
            eq((await after.get({block: false})).data, "direct");
            eq(await after.count(), 0);
            await db.transaction(async tx => {
                await tx.queue("after-fields").put("scoped", 1);
                eq((await tx.queue("after-fields").get({block: false})).data, "scoped");
            });
            eq(await after.count(), 0);
            await db.close();

            // Reopening the file preserves the exact rows and their values.
            db = await new AsyncBeaverDB("/file-exchange.db").connect();
            for (const [name, count] of [["fields", 4], ["stamps", 2]]) {
                await failQueue(name, count);
                await failQueue(name, count);
            }
            const reopened = db.queue("after-fields");
            await reopened.put("reopened", 2);
            eq((await reopened.get({block: false})).data, "reopened");
            eq(await reopened.count(), 0);
            await db.close();
        } else if (message.phase === "exchange") {
            const db = await new AsyncBeaverDB("/exchange.db").connect();
            await exchange(db, message.format, message.dump, message.expected);
            await db.close();
            return;
        }
        self.postMessage({checks});
    } catch (error) {
        self.postMessage({error: error.stack, code: error.code, checks});
    }
};
