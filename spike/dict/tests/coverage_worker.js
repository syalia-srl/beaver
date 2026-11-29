import {AsyncBeaverDB} from "../web/beaver.js";
import {inspect_list_input, open_db, Tx} from "../web/pkg/beaver_dict.js";

let checks = 0;
function check(condition, message) {
    if (!condition) throw Error(message);
    checks++;
}

async function rejects(operation, expected) {
    try { await operation(); }
    catch (error) {
        check(typeof expected === "string" ? error.code === expected : expected(error),
            `unexpected rejection: ${error.code} ${error.stack}`);
        return;
    }
    throw Error("expected rejection");
}

async function startup() {
    const db = new AsyncBeaverDB(":memory:");
    const fetch = self.fetch;
    const offline = new TypeError("injected Wasm download failure");
    self.fetch = () => Promise.reject(offline);
    try {
        const opening = db.connect();
        const closing = db.close();
        await rejects(() => opening, error => error === offline);
        await closing;
    } finally {
        self.fetch = fetch;
    }
    check(await db.connect() === db, "retry after failed download");
    check(await db.connect() === db, "connect twice");
    const closing = db.close();
    check(await db.connect() === db, "reconnect during close");
    await closing;
    return db;
}

async function transactions(db) {
    const root = db.list("root");
    await rejects(() => db.transaction(null), "INVALID_DATA");
    await rejects(() => db.transaction(() => {}, {write: 1}), "INVALID_DATA");
    const original = Error("callback failed");
    const rollback = Error("injected rollback reporting failure");
    const finish = Tx.prototype.finish;
    try {
        Tx.prototype.finish = async function (commit) {
            await finish.call(this, commit);
            if (!commit) throw rollback;
        };
        await rejects(() => db.transaction(async tx => {
            await tx.list("root").push(1);
            throw original;
        }), error => error instanceof AggregateError && error.errors[0] === original &&
            error.errors[1] === rollback && error.errors.length === 2);
        check(await root.count() === 0, "rollback removed the staged row");
        Tx.prototype.finish = async function (commit) {
            await finish.call(this, commit);
            if (!commit) await finish.call(this, false);
        };
        await rejects(() => db.transaction(() => { throw original; }), error => error === original);
    } finally {
        Tx.prototype.finish = finish;
    }
    let escaped;
    await db.transaction(tx => { escaped = tx; });
    await rejects(() => escaped.use(root), "SESSION_CLOSED");

    let closing, closedScopeCheck;
    await rejects(() => db.transaction(async tx => {
        closing = db.close();
        await Promise.resolve(); // The root starts draining before the child releases its scope.
        closedScopeCheck = rejects(() => tx.use(root), "SESSION_CLOSED");
    }), "CANCELLED");
    await closedScopeCheck;
    await closing;
    await rejects(() => db.list("closed"), "SESSION_CLOSED");
}

async function dictionary(db) {
    const dict = db.dict("old");
    await rejects(() => dict.setBatch(null), "INVALID_DATA");
    await rejects(() => dict.setBatch({}), "INVALID_DATA");
    await rejects(() => dict.batched(null), "INVALID_DATA");
    let batch;
    await dict.batched(writer => { batch = writer; });
    await rejects(() => batch.set("late", 1), "SESSION_CLOSED");
    await db.transaction(async tx => {
        const scoped = tx.use(dict);
        await scoped.set("key", 1);
        check(await scoped.pop("key") === 1, "scoped dictionary pop");
    });
    await dict.setBatch([["a", 1], ["b", 2]]);
    const cursor = dict.keys();
    check((await cursor.next()).value === "a", "first entry from a multi-entry page");
    await db.close();
    await rejects(() => cursor.next(), "SESSION_CLOSED");
    await db.connect();
}

async function malformedOperations() {
    const db = await open_db(":memory:", 0, false);
    const dict = db.dict("old");
    const list = db.list("new");
    const cancel = new Promise(() => {});
    const signal = new AbortController().signal;
    try {
        await rejects(() => dict.call("unknown", "", "null", undefined, cancel, signal), "INVALID_DATA");
        await rejects(() => list.call("unknown", 0n, "null", cancel, signal), "INVALID_DATA");
        for (const input of ['"unclosed', '"trailing\\', '-']) {
            await rejects(() => dict.call("set", "key", input, undefined, cancel, signal), "INVALID_DATA");
            await rejects(() => list.call("push", 0n, input, cancel, signal), "INVALID_DATA");
        }
        await rejects(() => inspect_list_input(Uint8Array.of(0xff), false), "INVALID_DATA");
        await rejects(() => inspect_list_input(new TextEncoder().encode('{"items":[9007199254740992]}'), false), "INVALID_DATA");
        const unsafe = "9007199254740992";
        await rejects(() => dict.call("set", "key", unsafe, undefined, cancel, signal), "INVALID_DATA");
        for (const op of ["contains", "set", "push", "prepend", "insert"]) {
            await rejects(() => list.call(op, 0n, unsafe, cancel, signal), "INVALID_DATA");
        }
        await rejects(() => list.batch(["null"], [unsafe], cancel, signal), "INVALID_DATA");
        await rejects(() => dict.call("set", "key", "1", -1, cancel, signal), "INVALID_DATA");
        for (const op of ["fetch", "pop", "batch"]) {
            await rejects(() => dict.call(op, "key", "-", undefined, cancel, signal), "INVALID_DATA");
        }
        await rejects(() => dict.page(false, undefined, 0, cancel, signal), "INVALID_DATA");
        const tx = await db.session(true, undefined, cancel, signal);
        const scoped = tx.list("new");
        const scopedDict = tx.dict("old");
        try {
            await rejects(() => db.session(true, undefined, cancel, signal), "LOCK_TIMEOUT");
            await rejects(() => tx.encrypted_dict("vault", "", cancel, signal), "CREDENTIALS_REQUIRED");
            await tx.finish(false);
            await rejects(() => tx.nested(), "SESSION_CLOSED");
            for (const op of ["fetch", "contains", "clear", "batch"]) {
                const input = op === "batch" ? '[["key",1,null]]' : "null";
                await rejects(() => scopedDict.call(op, "key", input, undefined, cancel, signal), "SESSION_CLOSED");
            }
            await rejects(() => scopedDict.page(false, undefined, 1, cancel, signal), "SESSION_CLOSED");
            for (const op of ["count", "contains", "push", "prepend", "insert", "clear"]) {
                await rejects(() => scoped.call(op, 0n, "null", cancel, signal), "SESSION_CLOSED");
            }
            await rejects(() => scoped.slice(undefined, undefined, 1n, cancel, signal), "SESSION_CLOSED");
            await rejects(() => scoped.batch(["null"], [], cancel, signal), "SESSION_CLOSED");
        } finally {
            scopedDict.free();
            scoped.free();
            tx.free();
        }
        check(await dict.call("count", "", "null", undefined, cancel, signal) === "0", "dictionary unchanged");
        check(await list.call("count", 0n, "null", cancel, signal) === "0", "list unchanged");
    } finally {
        list.free();
        dict.free();
        db.free();
    }
}

self.onmessage = async ({data}) => {
    try {
        if (data.phase === "unsupported-schema") {
            await rejects(() => new AsyncBeaverDB("/file-exchange.db").connect(), "UNSUPPORTED_SCHEMA");
        } else {
            const db = await startup();
            await dictionary(db);
            await transactions(db);
            await malformedOperations();
        }
        self.postMessage({checks});
    } catch (error) {
        self.postMessage({error: error.stack, checks});
    }
};
