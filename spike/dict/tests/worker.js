import {AsyncBeaverDB} from "../web/beaver.js";

// Test-only synthetic credential shared across the worker lifetimes.
const credential = "fixture credential";
let checks = 0;

function equal(actual, expected) {
    if (JSON.stringify(actual) !== JSON.stringify(expected)) {
        throw Error(`expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
    }
    checks++;
}

async function rejects(promise, code) {
    try { await promise; }
    catch (error) { equal(error.code, code); return; }
    throw Error(`expected ${code}`);
}

async function collect(iterator) {
    const items = [];
    for await (const item of iterator) items.push(item);
    return items;
}

const delay = ms => new Promise(resolve => setTimeout(resolve, ms));

async function operations(db, d) {
    const cases = await (await fetch("./cases.json")).json();
    for (const [op, args, expected] of cases) equal((await d[op](...args)) ?? null, expected);
    await rejects(d.get("absent"), "MISSING_KEY");
    await rejects(d.delete("absent"), "MISSING_KEY");
    await rejects(db.dict("__security__").count(), "INVALID_DATA");
    await rejects(d.set("bad", Infinity), "INVALID_DATA");
    await rejects(d.set("bad", 2 ** 53), "INVALID_DATA");
    await rejects(d.set("bad", {lost: undefined}), "INVALID_DATA");
    await rejects(d.set("bad", {sparse: Array(1)}), "INVALID_DATA");
    await rejects(d.set("\ud800", 0), "INVALID_DATA");
    await rejects(d.set("bad", "\ud800"), "INVALID_DATA");
    equal(await d.contains("bad"), false);
    await rejects(d.setBatch(["ab"]), "INVALID_DATA");

    const property = "$serde_json::private::Number";
    const marker = {[property]: "42"};
    const nested = {array: [marker, {[property]: "label", second: 42}]};
    await d.set("marker", marker);
    equal(await d.get("marker"), marker);
    await d.setBatch([["marker", nested]]);
    equal(await d.get("marker"), nested);
    equal(await d.pop("marker"), nested);
    equal(await d.fetch("marker", marker), marker);
    equal(await d.pop("marker", marker), marker);

    await d.set("ttl", 1, 0.01);
    await delay(40);
    equal(await d.contains("ttl"), true);
    equal(await d.fetch("ttl", "expired"), "expired");
    equal(await d.contains("ttl"), false);
    await d.set("ttl", 1, 0.01);
    await d.set("ttl", 2);
    await delay(40);
    equal(await d.pop("ttl"), 2);

    await d.setBatch([["a", 1], ["", 0], ["κ", 3], ["a", 2], ["é", 4]]);
    await rejects(d.batched(batch => {
        batch.set("b", 2);
        batch.set("c", 3, -1);
    }), "INVALID_DATA");
    const record = {version: 1};
    await d.batched(batch => {
        batch.set("nested", record);
        record.version = 2;
    });
    equal(await collect(d.keys({pageSize: 2})), ["", "a", "nested", "é", "κ"]);
    equal(await collect(d.values({pageSize: 2})), [0, 2, {version: 1}, 4, 3]);
    equal(await collect(d), ["", "a", "nested", "é", "κ"]);
    await rejects(d.items({pageSize: 65537}).next(), "INVALID_DATA");
    for await (const key of d.keys({pageSize: 2})) {
        equal(key, "");
        break;
    }
    await d.clear();
    const controller = new AbortController();
    const early = d.set("canceled-before-wasm", true, undefined, {signal: controller.signal});
    queueMicrotask(() => controller.abort());
    await rejects(early, "CANCELLED");
    equal(await d.count(), 0);
    await d.set("saved", 17);
}

async function encryption(db, secret) {
    const safe = await db.encryptedDict("private", secret);
    equal(Object.keys(safe), []);
    equal(JSON.stringify(safe), "{}");
    await safe.set("persist", {message: "encrypted value"});
    await rejects(db.dict("private").get("persist"), "CREDENTIALS_REQUIRED");
    await rejects(db.dict("private").keys().next(), "CREDENTIALS_REQUIRED");
    await rejects(db.encryptedDict("private", "incorrect"), "INCORRECT_CREDENTIALS");
    await rejects(db.encryptedDict("contract", secret), "PLAINTEXT_DICTIONARY");
    await db.transaction(async tx => {
        const scoped = tx.use(safe);
        await scoped.set("scope", true);
        equal(await scoped.get("scope"), true);
        await tx.transaction(async child => equal(await child.use(scoped).get("scope"), true));
        const inside = await tx.encryptedDict("created-in-scope", secret);
        await inside.load('{"key":"inside","value":true}', {format: "jsonl"});
    });
    equal(await safe.get("scope"), true);
    equal(JSON.parse(await safe.dump()).metadata.encrypted, true);
    equal(await (await db.encryptedDict("created-in-scope", secret)).get("inside"), true);
    return safe;
}

async function interchange(db) {
    const d = db.dict("interchange");
    const file = await (await navigator.storage.getDirectory()).getFileHandle("dictionary-dump.json", {create: true});
    for (const format of ["json", "jsonl"]) {
        const document = (first, last) => format === "json" ? `{"items":[${first},${last}]}` : `${first}\n\n${last}`;
        const first = '{"key":"new","value":{"fraction":1.25,"max":9007199254740991}}';
        const last = '{"key":"new","value":{"fraction":1.5,"max":9007199254740991}}';
        const options = {format};
        await d.clear();
        await d.set("old", true);
        for (const strategy of ["append", "overwrite"]) {
            for (const bad of ['{"key":"last","value":', '{"key":"last"}', '{"key":"last","value":9.007199254740992e15}']) {
                await rejects(d.load(document(first, bad), {format, strategy}), "INVALID_DATA");
                equal(await collect(d.items()), [["old", true]]);
            }
        }
        await d.load(new Blob([document(first, last)]), {format, strategy: "append"});
        equal(await collect(d.items()), [["new", {fraction: 1.5, max: Number.MAX_SAFE_INTEGER}], ["old", true]]);
        await d.load(new TextEncoder().encode(document(first, first)), options);
        equal(await d.contains("old"), false);
        const text = await d.dump(options);
        equal(await d.dump({format, sink: file}), undefined);
        equal(await (await file.getFile()).text(), text);
        const copy = db.dict("copy");
        await copy.load(await file.getFile(), options);
        equal(await collect(copy.items()), await collect(d.items()));
        await rejects(db.dict("private").dump({format, sink: file}), "CREDENTIALS_REQUIRED");
        equal(await (await file.getFile()).text(), text);
        const abort = AbortSignal.abort();
        await rejects(d.dump({format, sink: file, signal: abort}), "CANCELLED");
        equal(await (await file.getFile()).text(), text);
        await rejects(d.load(document(first, last), {format, signal: abort}), "CANCELLED");
        equal(await d.dump(options), text);
        const marker = String.raw`{"key":"marker","value":[{"\u0024serde_json::private::Number":"42"},{"$serde_json::private::Number":"text","second":42}]}`;
        const expected = [
            {"$serde_json::private::Number": "42"},
            {"$serde_json::private::Number": "text", second: 42},
        ];
        await d.load(document(marker, marker), {format, strategy: "append"});
        equal(await d.get("marker"), expected);
        await copy.load(await d.dump(options), options);
        equal(await copy.get("marker"), expected);
        const unsafe = '{"key":"large","value":340282366920938463463374607431768211455}';
        await rejects(d.load(document(marker, unsafe), options), "INVALID_DATA");
        equal(await d.get("marker"), expected);
    }
    await rejects(d.load(Uint8Array.of(255)), "INVALID_DATA");
    const original = await (await file.getFile()).text();
    const exportAbort = new AbortController();
    const createWritable = file.createWritable.bind(file);
    file.createWritable = async () => {
        const writable = await createWritable();
        exportAbort.abort();
        return writable;
    };
    await rejects(d.dump({sink: file, signal: exportAbort.signal}), "CANCELLED");
    equal(await (await file.getFile()).text(), original);
    const importAbort = new AbortController();
    class InterruptedBlob extends Blob {
        arrayBuffer() {
            importAbort.abort();
            return new Promise(() => {});
        }
    }
    await rejects(d.load(new InterruptedBlob(), {signal: importAbort.signal}), "CANCELLED");
    equal(await d.contains("new"), true);
    await db.transaction(async tx => {
        const scoped = tx.use(d);
        await rejects(scoped.load('{"key":"discard","value":1}\n{"key":', {format: "jsonl"}), "INVALID_DATA");
        equal(await scoped.contains("new"), true);
        await scoped.set("after-failure", true);
    });
    equal(await d.get("after-failure"), true);
}

async function transactions(db, d) {
    let blocked;
    let scoped;
    try {
        await db.transaction(async tx => {
            scoped = tx.use(d);
            await scoped.delete("saved");
            await tx.dict("other").set("discarded", true);
            blocked = d.get("saved");
            equal(await scoped.contains("saved"), false);
            await rejects(db.transaction(() => {}, {timeoutMs: 0}), "LOCK_TIMEOUT");
            await rejects(db.transaction(() => {}, {timeoutMs: 15}), "LOCK_TIMEOUT");
            const controller = new AbortController();
            const waiting = db.transaction(() => { throw Error("canceled callback ran"); }, {signal: controller.signal});
            const check = rejects(waiting, "CANCELLED");
            await delay(5);
            controller.abort();
            await check;
            throw Error("abort");
        });
    } catch (error) { equal(error.message, "abort"); }
    equal(await blocked, 17);
    await rejects(scoped.get("saved"), "SESSION_CLOSED");
    equal(await db.dict("other").contains("discarded"), false);

    await db.transaction(async tx => {
        try {
            await tx.transaction(async child => {
                await child.dict("other").set("nested", true);
                throw Error("caught");
            });
        } catch (error) { equal(error.message, "caught"); }
    }, {write: false});
    equal(await db.dict("other").get("nested"), true);

    const controller = new AbortController();
    let continued;
    let finished;
    let late;
    const release = new Promise(resolve => { continued = resolve; });
    const detached = new Promise((resolve, reject) => { finished = {resolve, reject}; });
    const task = db.transaction(async tx => {
        late = tx.use(d);
        await late.set("saved", "canceled");
        controller.abort();
        await release;
        rejects(late.set("saved", "too late"), "SESSION_CLOSED").then(finished.resolve, finished.reject);
    }, {signal: controller.signal});
    await rejects(task, "CANCELLED");
    continued();
    await detached;
    equal(await d.get("saved"), 17);
    await rejects(late.get("saved"), "SESSION_CLOSED");

    await db.transaction(async () => {
        const controller = new AbortController();
        const check = rejects(d.set("pending", true, undefined, {signal: controller.signal}), "CANCELLED");
        await delay(5);
        controller.abort();
        await check;
    });
    equal(await d.contains("pending"), false);
}

self.onmessage = async ({data}) => {
    try {
        const db = await new AsyncBeaverDB("/contract.db").connect();
        const d = db.dict("contract");
        if (data === "interrupt") {
            const safe = await db.encryptedDict("private", credential);
            await db.transaction(async tx => {
                const plain = tx.use(d);
                const encrypted = tx.use(safe);
                await plain.set("saved", "uncommitted");
                await encrypted.set("persist", "uncommitted");
                equal(await plain.get("saved"), "uncommitted");
                equal(await encrypted.get("persist"), "uncommitted");
                postMessage({ok: true, checks});
                await new Promise(() => {});
            });
        } else if (data === "reopen") {
            equal(await d.get("saved"), 17);
            equal(await db.dict("other").contains("discarded"), false);
            await rejects(db.encryptedDict("private", "incorrect"), "INCORRECT_CREDENTIALS");
            await rejects(db.dict("private").count(), "CREDENTIALS_REQUIRED");
            const safe = await db.encryptedDict("private", credential);
            equal(await safe.get("persist"), {message: "encrypted value"});
            equal(await safe.get("scope"), true);
        } else {
            await operations(db, d);
            const safe = await encryption(db, credential);
            await interchange(db);
            await transactions(db, d);
            const memory = new AsyncBeaverDB(":memory:", {timeoutMs: 15});
            await Promise.all([memory.connect(), memory.connect()]);
            const memoryDict = memory.dict("memory");
            await memoryDict.set("key", 1);
            await memory.transaction(async () => {
                await rejects(memoryDict.get("key"), "LOCK_TIMEOUT");
            });
            let ready;
            const started = new Promise(resolve => { ready = resolve; });
            const unfinished = memory.transaction(async tx => {
                await tx.use(memoryDict).set("key", 2);
                ready();
                await new Promise(() => {});
            });
            const closing = rejects(unfinished, "CANCELLED");
            await started;
            await memory.close();
            await closing;
            await memory.connect();
            equal(await memory.dict("memory").count(), 0);
            await memory.close();
            await db.close();
            await rejects(safe.get("persist"), "SESSION_CLOSED");
            await db.connect();
            equal(await db.dict("contract").get("saved"), 17);
        }
        await db.close();
        postMessage({ok: true, checks});
    } catch (error) { postMessage({ok: false, error: String(error.stack ?? error)}); }
};
