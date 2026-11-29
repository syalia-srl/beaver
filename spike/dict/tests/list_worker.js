import {AsyncBeaverDB} from "../web/beaver.js";
import init, {open_db} from "../web/pkg/beaver_dict.js";

let checks = 0;
const eq = (actual, expected) => {
    if (JSON.stringify(actual) !== JSON.stringify(expected)) {
        throw Error(`expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
    }
    checks++;
};
async function rejects(fn, code, type = Error) {
    try { await fn(); }
    catch (error) {
        if (!(error instanceof type) || error.code !== code) throw error;
        checks++;
        return;
    }
    throw Error(`expected ${code}`);
}
async function rejectsWith(fn, expected) {
    try { await fn(); }
    catch (error) {
        eq(error === expected, true);
        return;
    }
    throw Error("expected injected failure");
}
const all = async list => Array.fromAsync(list);
const latch = () => Promise.withResolvers();

async function contract(db) {
    const list = db.list("records");
    await rejects(() => db.list("records", {validate: true}), "INVALID_DATA");
    await rejects(() => db.list("\uD800"), "INVALID_DATA");
    eq(await list.count(), 0);
    eq(await list.pop(), undefined);
    eq(await list.deque(), undefined);
    eq(await list.writeBatch([], []), undefined);
    eq(await list.push(null), undefined);
    eq(await list.pop(), null);
    await list.writeBatch([1, 2], [3, 4]);
    const stored = {z: 9, a: [false, "café"]};
    await list.push(stored);
    eq(await list.contains({a: [false, "café"], z: 9}), true);
    eq(await list.contains(true), false);
    eq(await list.contains("1"), false);
    await list.insert(-(2n ** 100n), 0);
    await list.insert(2n ** 100n, 10);
    await list.insert(2, 5);
    await list.prepend(-1);
    await list.set(-1n, 11);
    await list.delete(-2);
    eq(await list.get(-1), 11);
    eq(await list.get({start: -4, stop: -1}), [3, 1, 2]);
    eq(await list.getSlice({start: -(2n ** 100n), stop: 2n ** 100n}), [-1, 0, 4, 5, 3, 1, 2, 11]);
    eq(await list.getSlice({start: 6, stop: 2}), []);
    for (const step of [0, -1, 2]) await rejects(() => list.get({step}), "INVALID_DATA");
    for (const bad of [0.1, NaN, Number.MAX_SAFE_INTEGER + 1, "0", null]) {
        await rejects(() => list.get(bad), "INVALID_DATA");
    }
    await rejects(() => list.get(new Date()), "INVALID_DATA");
    await rejects(() => list.get({starts: 2}), "INVALID_DATA");
    await rejects(() => list.getSlice(null), "INVALID_DATA");
    await rejects(() => list.get(2n ** 100n), "LIST_INDEX", RangeError);
    await rejects(() => list.get(-9), "LIST_INDEX", RangeError);
    await rejects(() => list.set(8, 0), "LIST_INDEX", RangeError);
    await rejects(() => list.delete(-9), "LIST_INDEX", RangeError);
    for (const bad of [undefined, Infinity, 1n, new Date(), [, 1], {get v() { return 1; }}]) {
        await rejects(() => list.push(bad), "INVALID_DATA");
    }
    const oddArray = [, 1];
    oddArray.other = 2;
    await rejects(() => list.push(oddArray), "INVALID_DATA");
    await rejects(() => list.push({[Symbol()]: 1}), "INVALID_DATA");
    const cycle = {};
    cycle.cycle = cycle;
    await rejects(() => list.push(cycle), "INVALID_DATA");
    let deep = null;
    for (let n = 0; n < 126; n++) deep = [deep];
    await rejects(() => list.push(deep), "INVALID_DATA");
    for (let n = 0; n < 8000; n++) deep = [deep];
    await rejects(() => list.push(deep), "INVALID_DATA");
    const proxyError = new Error("access denied");
    await rejectsWith(() =>
        list.push(new Proxy({}, {getPrototypeOf() { throw proxyError; }})), proxyError);
    await rejects(() => list.writeBatch(null, []), "INVALID_DATA");
    await rejects(() => list.batched(null), "INVALID_DATA");
    const pending = {value: 12};
    let escaped;
    await list.batched(batch => {
        escaped = batch;
        batch.push(pending);
        pending.value = -1;
        batch.prepend("a");
        batch.prepend("b");
    });
    await rejects(() => escaped.push("late"), "SESSION_CLOSED");
    await rejects(() => list.batched(batch => {
        batch.push("lost");
        batch.push(undefined);
    }), "INVALID_DATA");
    eq(await list.get(-1), {value: 12});

    const snapshot = list.values();
    eq(await snapshot.next(), {value: "b", done: false});
    await list.clear();
    eq(await snapshot.next(), {value: "a", done: false});
    await snapshot.return();
    const abortIterator = new AbortController();
    await list.load('{"items":[null,false]}');
    const iterator = list.values({signal: abortIterator.signal});
    eq(await iterator.next(), {value: null, done: false});
    abortIterator.abort();
    await rejects(() => iterator.next(), "CANCELLED");

    eq(await list.deque(), null);
    eq(await list.pop(), false);
    const abortBatch = new AbortController();
    const batching = latch();
    const stopped = list.batched(batch => {
        batch.push(9);
        batching.resolve();
        return new Promise(() => {});
    }, {signal: abortBatch.signal});
    await batching.promise;
    abortBatch.abort();
    await rejects(() => stopped, "CANCELLED");
    eq(await list.count(), 0);
}

async function formats(db) {
    const list = db.list("formats");
    const initial = [null, false, {"__proto__": null, a: "café"}, ["\\", "\""]];
    const plain = JSON.stringify({items: initial});
    await list.load(plain.replace('{', '{"metadata":{"ignored":9007199254740993},'));
    const copy = db.list("copy");
    const dump = JSON.parse(await list.dump());
    eq(dump.items, initial);
    eq([dump.metadata.type, dump.metadata.name, dump.metadata.count], ["List", "formats", 4]);
    eq(Number.isFinite(Date.parse(dump.metadata.dump_date)), true);
    const lines = await list.dump({format: "jsonl"});
    await copy.load(new TextEncoder().encode(lines), {format: "jsonl"});
    await copy.load(new Blob(["\n", lines, "\n"]), {format: "jsonl", strategy: "append"});
    eq(await all(copy), [...initial, ...initial]);
    for (const [source, options] of [
        [null, {}], ["\uD800", {}], ["{}", {}], ['{"items":[],"items":[]}', {}],
        ['{"items":[1,{"x":1,"x":2}]}', {}], ['{"items":[1,NaN]}', {}],
        ['{"items":[1,9007199254740992]}', {}], ['{"items":[1,1e999]}', {}],
        ['2\n{"bad"\n', {format: "jsonl"}], [new Uint8Array([0xff]), {}],
        [plain, {format: "yaml"}], [plain, {strategy: "replace"}],
    ]) {
        for (const strategy of ["overwrite", "append"]) {
            await rejects(() => list.load(source, {strategy, ...options}), "INVALID_DATA");
            eq(await all(list), initial);
        }
    }
    await rejects(() => list.dump({sink: 42}), "INVALID_DATA");
    const dir = await navigator.storage.getDirectory();
    const sink = await dir.getFileHandle("list.jsonl", {create: true});
    await list.dump({format: "jsonl", sink});
    eq(await (await sink.getFile()).text(), lines);

    const rolledBack = new Error("rollback after publication");
    await rejectsWith(() => db.transaction(async tx => {
        const scoped = tx.use(list);
        await scoped.load("55", {format: "jsonl"});
        await scoped.dump({format: "jsonl", sink});
        throw rolledBack;
    }), rolledBack);
    eq(await (await sink.getFile()).text(), "55\n");
    eq(await all(list), initial);
    await list.dump({format: "jsonl", sink});

    const saved = FileSystemFileHandle.prototype.createWritable;
    try {
        for (const failure of ["create", "write", "close", "cancel"]) {
            const stop = new AbortController();
            const fault = new Error(failure);
            FileSystemFileHandle.prototype.createWritable = async function () {
                if (failure === "create") throw fault;
                const output = await saved.call(this);
                return {
                    async write(bytes) {
                        await output.write(bytes);
                        if (failure === "write") throw fault;
                        if (failure === "cancel") stop.abort();
                    },
                    async close() { throw fault; },
                    async abort() {
                        await output.abort();
                        if (failure === "close") throw new Error("secondary abort failure");
                    },
                };
            };
            const publish = () => list.dump({sink, signal: stop.signal});
            if (failure === "cancel") await rejects(publish, "CANCELLED");
            else await rejectsWith(publish, fault);
            eq(await (await sink.getFile()).text(), lines);
        }
    } finally {
        FileSystemFileHandle.prototype.createWritable = saved;
    }
    const stop = new AbortController();
    const reading = latch();
    class SlowBlob extends Blob {
        async arrayBuffer() { reading.resolve(); return new Promise(() => {}); }
    }
    const load = list.load(new SlowBlob(), {signal: stop.signal});
    await reading.promise;
    stop.abort();
    await rejects(() => load, "CANCELLED");
    eq(await all(list), initial);
}

async function transactions(db) {
    const list = db.list("transactions");
    const dict = db.dict("transactions");
    const typed = db.list("transactions", {validate: value => {
        if (value === "throw") throw Error("schema");
        return Number.isInteger(value);
    }});
    let escaped, iterator;
    const other = await new AsyncBeaverDB(":memory:").connect();
    try {
        await db.transaction(async tx => {
            await rejects(() => tx.use(other.list("transactions")), "INVALID_DATA");
        });
    } finally { await other.close(); }
    eq(await db.transaction(async tx => {
        escaped = tx.list("transactions");
        await escaped.push(1);
        await tx.use(dict).set("one", 1);
        await tx.transaction(async inner => {
            await inner.use(escaped).push("bad");
            await inner.dict("transactions").set("nested", 2);
            await rejects(() => inner.use(typed).pop(), "INVALID_DATA");
        });
        const valid = tx.use(typed);
        await rejects(() => valid.deque({signal: AbortSignal.abort()}), "CANCELLED");
        await rejects(() => valid.load('{"items":[9,"bad"]}'), "INVALID_DATA");
        await rejects(() => valid.load('9\n"throw"\n', {format: "jsonl", strategy: "append"}), "INVALID_DATA");
        await rejects(() => valid.load('{"items":[{"x":0,"x":1}]}'), "INVALID_DATA");
        await rejects(() => valid.get(-1), "INVALID_DATA");
        await rejects(() => valid.writeBatch([8], ["bad"]), "INVALID_DATA");
        await rejects(() => valid.batched(batch => { batch.push(8); batch.prepend("bad"); }), "INVALID_DATA");
        eq(await all(escaped), [1, "bad"]);
        const cancelled = new AbortController();
        const cancelOnRead = tx.list("transactions", {validate: () => { cancelled.abort(); return true; }});
        await rejects(() => cancelOnRead.pop({signal: cancelled.signal}), "CANCELLED");
        eq(await all(escaped), [1, "bad"]);
        eq(await escaped.pop(), "bad");
        await valid.load('{"items":[2,3]}', {strategy: "append"});
        iterator = escaped.values();
        eq(await iterator.next(), {value: 1, done: false});
        return 42;
    }), 42);
    eq(await iterator.next(), {value: 2, done: false});
    await iterator.return();
    await rejects(() => escaped.get(0), "SESSION_CLOSED");
    eq(await dict.get("nested"), 2);
    eq(await all(list), [1, 2, 3]);

    const held = latch(), unhold = latch();
    const controller = new AbortController();
    const owner = db.transaction(async tx => {
        await tx.use(list).prepend(0);
        await tx.dict("transactions").set("rollback", true);
        held.resolve();
        await unhold.promise;
    }, {signal: controller.signal});
    await held.promise;
    await rejects(() => db.transaction(() => {}, {timeoutMs: 10}), "LOCK_TIMEOUT");
    const abortWaiting = new AbortController();
    const waiting = db.transaction(tx => tx.use(list).push(77), {signal: abortWaiting.signal});
    await Promise.resolve();
    abortWaiting.abort();
    await rejects(() => waiting, "CANCELLED");
    controller.abort();
    await rejects(() => owner, "CANCELLED");
    unhold.resolve();
    eq(await all(list), [1, 2, 3]);
    eq(await dict.contains("rollback"), false);
    eq(await Promise.all([list.pop(), list.pop(), list.deque()]), [3, 2, 1]);
    await db.transaction(async tx => {
        const records = tx.use(list);
        await records.writeBatch([1, 2, 3, 4], []);
        const controller = new AbortController();
        const first = records.pop();
        const canceled = records.pop({signal: controller.signal});
        const last = tx.transaction(inner => inner.use(records).pop());
        queueMicrotask(() => controller.abort());
        eq(await first, 4);
        await rejects(() => canceled, "CANCELLED");
        eq(await last, 3);
        eq(await all(records), [1, 2]);
    });
    const snapshot = list.values();
    eq(await snapshot.next(), {value: 1, done: false});
    await db.close();
    eq(await snapshot.next(), {value: 2, done: false});
    eq(await snapshot.next(), {done: true});
    await rejects(() => list.count(), "SESSION_CLOSED");
    await db.connect();
    eq(await all(db.list("transactions")), [1, 2]);
}

async function oracle(db, steps) {
    for (const sequence of steps) {
        await db.transaction(async tx => {
            const list = tx.list(`oracle-${sequence.seed}`);
            for (const {op, args, expected, indexError, state} of sequence.cases) {
                if (indexError) await rejects(() => list[op](...args), "LIST_INDEX", RangeError);
                else eq(await list[op](...args), expected?.value);
                eq(await list.count(), state.length);
                eq(await all(list), state);
            }
        });
    }
}

async function lowLevel() {
    await init();
    const db = await open_db(":memory:", 100, false);
    const list = db.list("raw");
    const never = new Promise(() => {});
    const signal = new AbortController().signal;
    try {
        await rejects(() => list.call("invalid", 0n, "", never, signal), "INVALID_DATA");
        await rejects(() => list.call("push", 0n, '{"x":1,"x":2}', never, signal), "INVALID_DATA");
        await rejects(() => list.batch(["1", "NaN"], [], never, signal), "INVALID_DATA");
        eq(await list.call("count", 0n, "", never, signal), "0");
    } finally {
        list.free();
        db.free();
    }
}

self.onmessage = async ({data}) => {
    try {
        if (data.phase === "contract") {
            const db = await new AsyncBeaverDB("/lists.db").connect();
            await contract(db);
            await formats(db);
            await transactions(db);
            await oracle(db, data.oracle);
            await db.close();
            await lowLevel();
        } else if (data.phase === "interrupt") {
            const db = await new AsyncBeaverDB("/lists.db").connect();
            await db.transaction(async tx => {
                await tx.list("transactions").load('{"items":[999]}');
                await tx.dict("transactions").set("interrupted", true);
                self.postMessage({checks}); // The harness terminates this active writer.
                await new Promise(() => {});
            });
            return;
        } else if (data.phase === "pool-blocked") {
            const db = new AsyncBeaverDB("/lists.db");
            await rejects(() => db.connect(), "STORAGE_ERROR");
            await db.close();
        } else if (data.phase === "reopen") {
            const db = await new AsyncBeaverDB("/lists.db").connect();
            eq(await all(db.list("transactions")), [1, 2]);
            eq(await db.dict("transactions").contains("interrupted"), false);
            for (const sequence of data.oracle) {
                eq(await all(db.list(`oracle-${sequence.seed}`)), sequence.state);
            }
            await db.close();
        } else if (data.phase === "file-stub" || data.phase === "file-roundtrip") {
            const db = await new AsyncBeaverDB("/file-exchange.db").connect();
            if (data.phase === "file-roundtrip") {
                await rejects(() => db.encryptedDict("bad-metadata", "fixture"), "SECURITY_METADATA");
                const encrypted = await db.encryptedDict("bad-ciphertext", "fixture");
                await rejects(() => encrypted.get("bad"), "INVALID_CIPHERTEXT");
                await rejects(() => db.transaction(tx => tx.use(encrypted).pop("bad")), "INVALID_CIPHERTEXT");
                eq(await encrypted.contains("bad"), true);
                const pop = db.dict("pop-failure");
                await rejects(() => pop.pop("unsafe"), "INVALID_DATA");
                eq(await pop.contains("unsafe"), true);
                const access = FileSystemSyncAccessHandle.prototype;
                const write = access.write;
                let failed = false;
                access.write = function (...args) {
                    if (!failed) {
                        failed = true;
                        throw new DOMException("injected OPFS write failure", "QuotaExceededError");
                    }
                    return write.apply(this, args);
                };
                try {
                    await rejects(() => pop.pop("protected"), "STORAGE_ERROR");
                    eq(failed, true);
                } finally {
                    access.write = write;
                }
                eq(await pop.get("protected"), 1);
                const records = db.list("exchange");
                eq(await all(records), data.expected);
                const unsafe = db.list("unsafe");
                await rejects(() => unsafe.get(0), "INVALID_DATA");
                await rejects(() => unsafe.getSlice(), "INVALID_DATA");
                await rejects(() => unsafe.pop(), "INVALID_DATA");
                await db.transaction(async tx => {
                    const scoped = tx.use(unsafe);
                    await rejects(() => scoped.deque(), "INVALID_DATA");
                    eq(await scoped.count(), 1);
                });
                const sink = await (await navigator.storage.getDirectory()).getFileHandle("unsafe", {create: true});
                const committed = await sink.createWritable();
                await committed.write("previous");
                await committed.close();
                await rejects(() => unsafe.dump({sink}), "INVALID_DATA");
                eq(await (await sink.getFile()).text(), "previous");
                for (const strategy of ["append", "overwrite"]) {
                    await rejects(() => records.load('{"items":[888,999]}', {strategy}), "STORAGE_ERROR");
                    eq(await all(records), data.expected);
                }
                await records.push("sqlite-from-browser");
            }
            await db.close();
        } else if (data.phase === "exchange") {
            const db = await new AsyncBeaverDB("/exchange.db").connect();
            const records = db.list("exchange");
            await records.load(data.dump, {format: data.format});
            eq(await all(records), data.expected);
            await records.push(["from-browser", null]);
            const dump = await records.dump({format: data.format});
            await db.close();
            self.postMessage({checks, dump});
            return;
        }
        self.postMessage({checks});
    } catch (error) {
        self.postMessage({error: error.stack, code: error.code, checks});
    }
};
