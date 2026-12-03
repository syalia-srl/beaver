import init, { check_sql_spool_recovery, inspect_list_input, open_db } from "./pkg/beaver_dict.js";

let runtime;
const dictionaries = new WeakMap();
const lists = new WeakMap();
const queues = new WeakMap();
const logs = new WeakMap();
const blobs = new WeakMap();
const documents = new WeakMap();
const sketches = new WeakMap();
const vectorManagers = new WeakMap();

function failure(code, message) {
    return Object.assign(new Error(message), {name: "BeaverError", code});
}

function invalid(message) {
    return failure("INVALID_DATA", message);
}

function closed() {
    return failure("SESSION_CLOSED", "session closed");
}

function cancelled() {
    return failure("CANCELLED", "operation canceled");
}

function checkAbort(signal) {
    if (signal?.aborted) throw cancelled();
}

function combine(...signals) {
    const present = signals.filter(signal => signal !== undefined);
    return present.length === 1 ? present[0] : AbortSignal.any(present);
}

async function abortable(signal, operation) {
    checkAbort(signal);
    let abort;
    const stopped = new Promise(resolve => { abort = resolve; });
    signal.addEventListener("abort", abort, {once: true});
    try {
        return await operation(stopped);
    } finally {
        signal.removeEventListener("abort", abort);
        abort();
    }
}

function beforeAbort(signal, operation) {
    return abortable(signal, stopped => Promise.race([
        stopped.then(() => { throw cancelled(); }),
        Promise.resolve().then(() => {
            checkAbort(signal);
            return operation();
        }),
    ]));
}

function string(value, label) {
    if (typeof value !== "string" || !value.isWellFormed()) {
        throw invalid(`${label} must be a well-formed string`);
    }
    return value;
}

function integer(value, min, max, label) {
    if (!Number.isInteger(value) || value < min || value > max) {
        throw invalid(`${label} must be an integer between ${min} and ${max}`);
    }
    return value;
}

function ttl(value) {
    if (value == null) return;
    if (!Number.isFinite(value) || value <= 0) {
        throw invalid("ttl_seconds must be finite and positive");
    }
    return value;
}

function priority(value) {
    if (typeof value !== "number" || !Number.isFinite(value)) {
        throw invalid("priority must be a finite number");
    }
    return value;
}

function queueTimeout(value) {
    if (value === undefined) return;
    if (!Number.isInteger(value) || value < 0 || value > 0xffffffff) {
        throw invalid("timeoutMs must be an integer between 0 and 4294967295");
    }
    return value;
}

function encode(value, canonical = false) {
    const ancestors = new Set();
    function copy(item) {
        if (item === null || typeof item === "boolean") return item;
        if (typeof item === "string") return string(item, "value");
        if (typeof item === "number" && Number.isFinite(item) &&
            (!Number.isInteger(item) || Number.isSafeInteger(item))) return item;
        if (typeof item !== "object" || ancestors.has(item)) {
            throw invalid("values must be acyclic portable JSON data");
        }
        const prototype = Object.getPrototypeOf(item);
        const array = Array.isArray(item);
        if (!array && prototype !== Object.prototype && prototype !== null) {
            throw invalid("JSON objects must be plain records");
        }
        ancestors.add(item);
        const result = array ? [] : Object.create(null);
        const keys = Object.keys(item);
        if (canonical && !array) keys.sort();
        if (array && keys.length !== item.length) throw invalid("JSON arrays must be dense");
        if (Object.getOwnPropertySymbols(item).length) throw invalid("symbol keys are unsupported");
        for (const [index, key] of keys.entries()) {
            if (array && key !== String(index)) throw invalid("JSON arrays must be dense");
            const descriptor = Object.getOwnPropertyDescriptor(item, string(key, "property name"));
            if (!("value" in descriptor)) throw invalid("JSON property accessors are unsupported");
            result[key] = copy(descriptor.value);
        }
        ancestors.delete(item);
        return result;
    }
    try {
        return JSON.stringify(copy(value));
    } catch (error) {
        if (error instanceof RangeError) throw invalid("JSON value is too deeply nested");
        throw error;
    }
}

const sqlCursorFinalizer = new FinalizationRegistry(({native, life}) => {
    life.retireSqlCursor(native).catch(() => {});
});

// Every callback scope owns its handles and drains its active calls before
// closing. The database uses the same lifetime mechanism for close().
class Lifetime {
    controller = new AbortController();
    handles = new Set();
    sqlCursors = new Set();
    pending = new Set();
    accepting = true;

    run(operation) {
        if (!this.accepting) return Promise.reject(closed());
        const task = Promise.resolve().then(operation);
        this.pending.add(task);
        const remove = () => this.pending.delete(task);
        task.then(remove, remove);
        return task;
    }

    retain(handle) {
        this.handles.add(handle);
        return handle;
    }

    retiring = new Map();

    retireSqlCursor(cursor) {
        if (this.retiring.has(cursor)) return this.retiring.get(cursor);
        if (!this.sqlCursors.delete(cursor)) return Promise.resolve();
        sqlCursorFinalizer.unregister(cursor);
        const task = cursor.close().finally(() => {
            cursor.free();
            this.retiring.delete(cursor);
        });
        this.retiring.set(cursor, task);
        return task;
    }

    async closeSqlCursors() {
        const results = await Promise.allSettled([
            ...this.retiring.values(),
            ...Array.from(this.sqlCursors, cursor => this.retireSqlCursor(cursor)),
        ]);
        const failure = results.find(result => result.status === "rejected");
        if (failure) throw failure.reason;
    }

    async release() {
        this.accepting = false;
        this.controller.abort();
        await Promise.allSettled(this.pending);
        try {
            await this.closeSqlCursors();
            check_sql_spool_recovery();
        } finally {
            for (const handle of this.handles) handle.free();
            this.handles.clear();
        }
    }
}

function dictionary(context, name, handle) {
    const result = new Dictionary();
    dictionaries.set(result, {context, name, handle});
    return result;
}

class SqlConnection {
    #context;

    constructor(context) { this.#context = context; }

    async cursor() {
        return this.#context.life.run(() => new SqlCursor(this.#context));
    }

    async execute(sql, parameters, options) {
        return (await this.cursor()).execute(sql, parameters, options);
    }

    async executemany(sql, parameters, options) {
        return (await this.cursor()).executemany(sql, parameters, options);
    }

    async executescript(sql, options) {
        return (await this.cursor()).executescript(sql, options);
    }

    async commit() { this.#finish(); }

    async rollback() { this.#finish(); }

    #finish() {
        if (!this.#context.life.accepting) throw closed();
        if (this.#context.parent) throw invalid("the transaction scope owns commit and rollback");
    }
}

class SqlCursor {
    #context;
    #native;
    #failure;
    #closed = false;
    #signal = new AbortController();
    #tail = Promise.resolve();
    columns = [];
    rowcount = -1;
    lastrowid = null;
    arraysize = 1;

    constructor(context) { this.#context = context; }

    get description() {
        return this.columns.length ? this.columns.map(name => [name, null, null, null, null, null, null]) : null;
    }

    #call(signal, operation, fetching = false) {
        const previous = this.#tail;
        const task = this.#context.life.run(async () => {
            await previous;
            if (fetching && this.#failure) throw this.#failure;
            if (this.#closed) throw closed();
            const active = combine(this.#context.signal, this.#signal.signal, signal);
            try {
                return await abortable(active, cancel => operation(cancel, active));
            } catch (error) {
                if (fetching) {
                    if (error.code === "CANCELLED") this.#closed = true;
                    else this.#failure ??= error;
                    try { await this.#reset(); } catch {}
                }
                throw error;
            }
        });
        this.#tail = task.catch(() => {});
        return task;
    }

    async #reset() {
        const native = this.#native;
        this.#native = undefined;
        if (native) await this.#context.life.retireSqlCursor(native);
    }

    #adopt([columns, , , lastrowid, rowcount]) {
        this.columns = columns;
        this.rowcount = rowcount ?? -1;
        this.lastrowid = lastrowid;
        return this;
    }

    async execute(sql, parameters, {signal} = {}) {
        return this.#call(signal, async (cancel, active) => {
            await this.#reset();
            this.#failure = undefined;
            this.#native = await this.#context.handle.sql_cursor(
                string(sql, "SQL"), parameters, cancel, active);
            const cursors = this.#context.life.sqlCursors;
            cursors.add(this.#native);
            sqlCursorFinalizer.register(this, {native: this.#native, life: this.#context.life}, this.#native);
            this.#adopt(this.#native.metadata());
            if (!this.#native.has_rows()) await this.#reset();
            return this;
        });
    }

    async executemany(sql, parameters, {signal} = {}) {
        return this.#call(signal, async (cancel, active) => {
            await this.#reset();
            this.#failure = undefined;
            return this.#adopt(await this.#context.handle.sql_executemany(
                string(sql, "SQL"), parameters, cancel, active));
        });
    }

    async executescript(sql, {signal} = {}) {
        return this.#call(signal, async (cancel, active) => {
            await this.#reset();
            this.#failure = undefined;
            this.#adopt(await this.#context.handle.sql_executescript(string(sql, "SQL"), cancel, active));
            this.rowcount = -1;
            return this;
        });
    }

    async #fetch(size, signal) {
        if (size !== -1) integer(size, 0, Number.MAX_SAFE_INTEGER, "fetch size");
        return this.#call(signal, async (cancel, active) => {
            const rows = [];
            while (this.#native && size !== 0) {
                const count = size < 0 ? 64 : Math.min(size, 64);
                const [, batch, , , rowcount] = await this.#native.fetch(count, cancel, active);
                this.rowcount = rowcount ?? -1;
                rows.push(...batch);
                if (!this.#native.has_rows()) {
                    await this.#reset();
                    break;
                }
                if (size > 0) size -= batch.length;
                // Let the worker receive abort and close messages between batches.
                await new Promise(resolve => setTimeout(resolve, 0));
                checkAbort(active);
            }
            return rows;
        }, true);
    }

    async fetchone({signal} = {}) { return (await this.#fetch(1, signal))[0] ?? null; }

    async fetchmany(size = this.arraysize, {signal} = {}) {
        return this.#fetch(size === 0 ? -1 : size, signal);
    }

    async fetchall({signal} = {}) { return this.#fetch(-1, signal); }

    async close() {
        this.#closed = true;
        this.#signal.abort();
        await this.#tail;
        await this.#reset();
        if (this.#failure) throw this.#failure;
    }

    async *[Symbol.asyncIterator]() {
        for (let row; (row = await this.fetchone()) !== null;) yield row;
    }
}

class Scope {
    #context;
    constructor(context) { this.#context = context; }

    get connection() { return new SqlConnection(this.#context); }

    dict(name) { return dictionary(this.#context, string(name, "name")); }

    async encryptedDict(name, secret, options) {
        return encrypted(this.#context, name, secret, options);
    }

    list(name, options) { return list(this.#context, name, options); }

    queue(name) { return queue(this.#context, string(name, "name")); }

    blob(name) { return blob(this.#context, string(name, "name")); }

    docs(name) { return docs(this.#context, name); }

    log(name, options) { return log(this.#context, name, options); }

    sketch(name, options) { return sketch(this.#context, name, options); }

    vectors(name, options) { return vectors(this.#context, name, options); }

    use(manager) {
        const source = queues.get(manager) ?? lists.get(manager) ?? dictionaries.get(manager) ?? logs.get(manager) ?? blobs.get(manager) ?? documents.get(manager) ?? sketches.get(manager) ?? vectorManagers.get(manager);
        const context = this.#context;
        let ancestor = context;
        while (ancestor && ancestor !== source?.context) ancestor = ancestor.parent;
        if (!ancestor) throw invalid("manager must belong to this database or an ancestor scope");
        if (!context.life.accepting || !ancestor.life.accepting) throw closed();
        if (queues.has(manager)) return queue(context, source.name);
        if (lists.has(manager)) return list(context, source.name, source);
        if (logs.has(manager)) return log(context, source.name, {indexed: source.indexed});
        if (blobs.has(manager)) return blob(context, source.name);
        if (documents.has(manager)) return docs(context, source.name);
        if (sketches.has(manager)) return sketch(context, source.name, source.options);
        if (vectorManagers.has(manager)) return vectors(context, source.name, source.options);
        const handle = source.handle && context.life.retain(source.handle.in_session(context.handle));
        return dictionary(context, source.name, handle);
    }

    async transaction(callback, options) {
        return transaction(this.#context, callback, options);
    }
}

async function encrypted(context, name, secret, {signal} = {}) {
    return context.life.run(async () => {
        const nameArg = string(name, "name");
        const secretArg = string(secret, "secret");
        const contextSignal = combine(context.signal, signal);
        const handle = await abortable(contextSignal, cancel =>
            context.handle.encrypted_dict(nameArg, secretArg, cancel, contextSignal));
        return dictionary(context, nameArg, context.life.retain(handle));
    });
}

async function transaction(parent, callback, {write = true, timeoutMs, signal} = {}) {
    if (typeof callback !== "function" || typeof write !== "boolean") {
        throw invalid("transaction requires a callback and a boolean write option");
    }
    if (timeoutMs !== undefined) integer(timeoutMs, 0, 0xffffffff, "timeoutMs");
    return parent.life.run(async () => {
        const life = new Lifetime();
        const active = combine(parent.signal, life.controller.signal, signal);
        checkAbort(active);
        const handle = parent.parent ? await parent.handle.nested() : await abortable(active,
            cancel => parent.handle.session(write, timeoutMs, cancel, active));
        const listQueue = parent.listQueue ?? {tail: Promise.resolve()};
        const scope = new Scope({parent, handle, life, signal: active, listQueue});
        let committing = false;
        try {
            const result = await beforeAbort(active, () => callback(scope));
            life.accepting = false;
            await beforeAbort(active, () => Promise.all(life.pending));
            checkAbort(active);
            await life.closeSqlCursors();
            check_sql_spool_recovery();
            committing = true;
            await handle.finish(true);
            await life.release();
            return result;
        } catch (error) {
            const failures = [error];
            try { await life.release(); }
            catch (cleanup) {
                if (cleanup !== error &&
                    !(cleanup.code === "SQL_SPOOL_RECOVERY_REQUIRED" && cleanup.code === error?.code)) failures.push(cleanup);
            }
            if (!committing) {
                try { await handle.finish(false); }
                catch (rollback) {
                    if (rollback.code !== "SESSION_CLOSED") {
                        failures.push(rollback);
                    }
                }
            }
            if (failures.length > 1) {
                throw new AggregateError(failures, "transaction cleanup failed", {cause: error});
            }
            throw error;
        } finally {
            handle.free();
        }
    });
}

export class AsyncBeaverDB {
    #path;
    #timeoutMs;
    #opening;
    #closing;
    #context;

    constructor(path, {timeoutMs = 5000} = {}) {
        this.#path = string(path, "path");
        this.#timeoutMs = integer(timeoutMs, 0, 0xffffffff, "timeoutMs");
    }

    async connect() {
        if (this.#closing) await this.#closing;
        this.#opening ??= this.#open();
        try {
            await this.#opening;
            return this;
        } finally {
            this.#opening = undefined;
        }
    }

    async #open() {
        if (this.#context) return;
        if (typeof DedicatedWorkerGlobalScope === "undefined" || !(self instanceof DedicatedWorkerGlobalScope)) {
            throw failure("STORAGE_ERROR", "Beaver requires a dedicated module worker");
        }
        runtime ??= init().catch(error => { runtime = undefined; throw error; });
        await runtime;
        const handle = await open_db(this.#path, this.#timeoutMs);
        const life = new Lifetime();
        this.#context = {handle, life, signal: life.controller.signal};
    }

    async close() {
        this.#closing ??= (async () => {
            try { await this.#opening; } catch { return; }
            const context = this.#context;
            this.#context = undefined;
            if (!context) return;
            try { await context.life.release(); }
            finally { context.handle.free(); }
        })();
        try { await this.#closing; }
        finally { this.#closing = undefined; }
    }

    #current() {
        if (!this.#context) throw closed();
        return this.#context;
    }

    get connection() { return new SqlConnection(this.#current()); }

    dict(name) { return dictionary(this.#current(), string(name, "name")); }
    list(name, options) { return list(this.#current(), name, options); }
    queue(name) { return queue(this.#current(), string(name, "name")); }
    blob(name) { return blob(this.#current(), string(name, "name")); }
    docs(name) { return docs(this.#current(), name); }
    log(name, options) { return log(this.#current(), name, options); }
    sketch(name, options) { return sketch(this.#current(), name, options); }
    vectors(name, options) { return vectors(this.#current(), name, options); }
    async encryptedDict(name, secret, options) { return encrypted(this.#current(), name, secret, options); }
    async transaction(callback, options) { return transaction(this.#current(), callback, options); }
}

async function onDictionary(dict, signal, operation) {
    const {context, name, handle} = dictionaries.get(dict);
    return context.life.run(async () => {
        const active = combine(context.signal, signal);
        checkAbort(active);
        const native = handle ?? context.handle.dict(name);
        try { return await operation(native, active); }
        finally { if (!handle) native.free(); }
    });
}

function interchange(format, strategy = "overwrite") {
    if (format !== "json" && format !== "jsonl") throw invalid("format must be json or jsonl");
    if (strategy !== "overwrite" && strategy !== "append") throw invalid("strategy must be overwrite or append");
    return format === "jsonl";
}

class Dictionary {
    get connection() { return new SqlConnection(dictionaries.get(this).context); }

    async #call(op, key, value, expires, signal) {
        return onDictionary(this, signal, async (native, active) => JSON.parse(
            await abortable(active, cancel => native.call(op, key, value, expires, cancel, active))));
    }

    async set(key, value, ttlSeconds, {signal} = {}) {
        await this.#call("set", string(key, "key"), encode(value), ttl(ttlSeconds), signal);
    }
    async get(key, {signal} = {}) { return this.#call("get", string(key, "key"), "null", undefined, signal); }
    async fetch(key, fallback = null, {signal} = {}) {
        return this.#call("fetch", string(key, "key"), encode(fallback), undefined, signal);
    }
    async pop(key, fallback = null, {signal} = {}) {
        const {context} = dictionaries.get(this);
        const keyArg = string(key, "key");
        const input = encode(fallback);
        if (context.parent) return this.#call("pop", keyArg, input, undefined, signal);
        return transaction(context, scope => scope.use(this).#call("pop", keyArg, input), {signal});
    }
    async delete(key, {signal} = {}) { await this.#call("delete", string(key, "key"), "null", undefined, signal); }
    async contains(key, {signal} = {}) { return this.#call("contains", string(key, "key"), "null", undefined, signal); }
    async count({signal} = {}) { return this.#call("count", "", "null", undefined, signal); }
    async clear({signal} = {}) { await this.#call("clear", "", "null", undefined, signal); }

    async setBatch(entries, {signal} = {}) {
        if (typeof entries?.[Symbol.iterator] !== "function") throw invalid("batch must be iterable");
        const batch = Array.from(entries, entry => {
            if (!Array.isArray(entry) || entry.length < 2 || entry.length > 3) {
                throw invalid("batch entries must be [key, value, ttlSeconds?] arrays");
            }
            const [key, value, ttlSeconds] = entry;
            return [string(key, "key"), value, ttl(ttlSeconds) ?? null];
        });
        await this.#call("batch", "", encode(batch), undefined, signal);
    }

    async batched(callback, {signal} = {}) {
        if (typeof callback !== "function") throw invalid("batched requires a callback");
        return onDictionary(this, signal, async (native, active) => {
            const entries = [];
            let collecting = true;
            try {
                await beforeAbort(active, () => callback(Object.freeze({set(key, value, ttlSeconds) {
                    if (!collecting) throw closed();
                    entries.push([string(key, "key"), JSON.parse(encode(value)), ttl(ttlSeconds) ?? null]);
                }})));
            } finally {
                collecting = false;
            }
            await abortable(active, cancel => native.call("batch", "", encode(entries), undefined, cancel, active));
        });
    }

    async *#iterate(keysOnly, {pageSize = 64, signal} = {}) {
        integer(pageSize, 1, 1024, "pageSize");
        const {context} = dictionaries.get(this);
        const active = combine(context.signal, signal);
        let after;
        while (true) {
            const page = await onDictionary(this, active, async (native, current) => JSON.parse(
                await abortable(current, cancel => native.page(keysOnly, after, pageSize, cancel, current))));
            for (const item of page) {
                if (!context.life.accepting) throw closed();
                checkAbort(active);
                yield item;
            }
            if (page.length < pageSize) return;
            after = keysOnly ? page.at(-1) : page.at(-1)[0];
        }
    }

    items(options) { return this.#iterate(false, options); }
    keys(options) { return this.#iterate(true, options); }
    async *values(options) { for await (const [, value] of this.items(options)) yield value; }
    [Symbol.asyncIterator]() { return this.keys(); }

    async load(source, {format = "json", strategy = "overwrite", signal} = {}) {
        const jsonl = interchange(format, strategy);
        return onDictionary(this, signal, async (native, active) => {
            const bytes = await inputBytes(source, active);
            await abortable(active, cancel => native.load(bytes, jsonl, strategy === "overwrite", cancel, active));
        });
    }

    async dump({format = "json", sink, signal} = {}) {
        const jsonl = interchange(format);
        checkSink(sink);
        return onDictionary(this, signal, async (native, active) => {
            const bytes = await abortable(active, cancel => native.dump(jsonl, cancel, active));
            return publishDump(bytes, sink, active);
        });
    }
}

async function inputBytes(source, signal) {
    if (typeof source === "string") return new TextEncoder().encode(string(source, "input"));
    if (source instanceof Uint8Array) return new Uint8Array(source);
    if (source instanceof Blob) return new Uint8Array(await beforeAbort(signal, () => source.arrayBuffer()));
    throw invalid("load requires UTF-8 text, a Uint8Array or a Blob");
}

function checkSink(sink) {
    if (sink !== undefined && !(sink instanceof FileSystemFileHandle)) {
        throw invalid("dump sink must be a FileSystemFileHandle");
    }
}

async function publishDump(bytes, sink, signal) {
    checkAbort(signal);
    if (sink === undefined) return new TextDecoder().decode(bytes);
    const output = await sink.createWritable();
    try {
        checkAbort(signal);
        await output.write(bytes);
        checkAbort(signal);
        await output.close();
    } catch (error) {
        try { await output.abort(); } catch { /* Preserve the original error. */ }
        throw error;
    }
}

const minIndex = -(2n ** 63n);
const maxIndex = 2n ** 63n - 1n;

function indexArgument(index, clamp = false) {
    if (typeof index !== "bigint" && !Number.isSafeInteger(index)) {
        throw invalid("list index must be a safe integer or bigint");
    }
    const value = BigInt(index);
    if (value >= minIndex && value <= maxIndex) return value;
    if (clamp) return value < minIndex ? minIndex : maxIndex;
    throw Object.assign(new RangeError(`list index out of range: ${index}`), {code: "LIST_INDEX"});
}

function list(context, name, {validate} = {}) {
    if (validate !== undefined && typeof validate !== "function") throw invalid("validate must be a function");
    const result = new BeaverList();
    lists.set(result, {context, name: string(name, "name"), validate});
    return result;
}

function validateItem(validate, value) {
    if (validate === undefined) return value;
    try {
        // A predicate may inspect its own copy without changing what is stored or returned.
        if (validate(structuredClone(value)) === true) return value;
    } catch (cause) {
        throw Object.assign(invalid("list value failed validation"), {cause});
    }
    throw invalid("list value failed validation");
}

function inListLifetime(manager, signal, operation) {
    const {context} = lists.get(manager);
    return context.life.run(() => {
        const active = combine(context.signal, signal);
        checkAbort(active);
        return operation(active);
    });
}

function onList(manager, signal, operation) {
    const {context, name} = lists.get(manager);
    return inListLifetime(manager, signal, async active => {
        const queue = context.listQueue;
        // Sibling and nested scopes share the same queue. In particular a
        // validated removal must hold its turn across reading and deleting.
        const previous = queue?.tail;
        let release;
        if (queue) queue.tail = new Promise(resolve => { release = resolve; });
        try {
            if (previous) await beforeAbort(active, () => previous);
            checkAbort(active);
            const native = context.handle.list(name);
            try { return await operation(native, active); }
            finally { native.free(); }
        } finally {
            // A canceled waiter must not let its successor overtake the holder.
            if (previous) previous.then(release);
        }
    });
}

class BeaverList {
    get connection() { return new SqlConnection(lists.get(this).context); }

    #decode(value) {
        return validateItem(lists.get(this).validate, value);
    }

    #encode(value) {
        const text = encode(value);
        this.#decode(JSON.parse(text));
        return text;
    }

    #call(op, index, input, signal) {
        return onList(this, signal, async (native, active) => {
            const text = await abortable(active, cancel => native.call(op, index, input, cancel, active));
            return text === undefined ? undefined : JSON.parse(text);
        });
    }

    async get(index, {signal} = {}) {
        if (index !== null && typeof index === "object") return this.getSlice(index, {signal});
        return this.#decode(await this.#call("get", indexArgument(index), "", signal));
    }

    async getSlice(slice = {}, {signal} = {}) {
        if (slice === null || typeof slice !== "object" ||
            (Object.getPrototypeOf(slice) !== Object.prototype && Object.getPrototypeOf(slice) !== null) ||
            Object.keys(slice).some(key => key !== "start" && key !== "stop" && key !== "step")) {
            throw invalid("slice must be a record with optional start, stop and step");
        }
        const {start, stop, step = 1} = slice;
        const first = start == null ? undefined : indexArgument(start, true);
        const last = stop == null ? undefined : indexArgument(stop, true);
        const stride = indexArgument(step, true);
        return onList(this, signal, async (native, active) => JSON.parse(
            await abortable(active, cancel => native.slice(first, last, stride, cancel, active))
        ).map(value => this.#decode(value)));
    }

    async set(index, value, {signal} = {}) {
        await this.#call("set", indexArgument(index), this.#encode(value), signal);
    }

    async delete(index, {signal} = {}) {
        await this.#call("delete", indexArgument(index), "", signal);
    }

    async count({signal} = {}) { return this.#call("count", 0n, "", signal); }
    async contains(value, {signal} = {}) { return this.#call("contains", 0n, this.#encode(value), signal); }
    async push(value, {signal} = {}) { await this.#call("push", 0n, this.#encode(value), signal); }
    async prepend(value, {signal} = {}) { await this.#call("prepend", 0n, this.#encode(value), signal); }
    async clear({signal} = {}) { await this.#call("clear", 0n, "", signal); }

    async insert(index, value, {signal} = {}) {
        await this.#call("insert", indexArgument(index, true), this.#encode(value), signal);
    }

    #remove(tail, signal) {
        const {context} = lists.get(this);
        if (!context.parent) return transaction(context, scope => scope.use(this).#remove(tail), {signal});
        return onList(this, signal, async (native, active) => {
            const index = tail ? -1n : 0n;
            const values = JSON.parse(await abortable(active, cancel =>
                native.slice(index, tail ? undefined : 1n, 1n, cancel, active)));
            if (!values.length) return undefined;
            const value = this.#decode(values[0]);
            await abortable(active, cancel => native.call("delete", index, "", cancel, active));
            return value;
        });
    }

    async pop({signal} = {}) { return this.#remove(true, signal); }
    async deque({signal} = {}) { return this.#remove(false, signal); }

    #batch(pushes, prepends, signal) {
        return onList(this, signal, (native, active) =>
            abortable(active, cancel => native.batch(pushes, prepends, cancel, active)));
    }

    async writeBatch(pushes, prepends, {signal} = {}) {
        const group = values => {
            if (typeof values?.[Symbol.iterator] !== "function") throw invalid("batch groups must be iterable");
            return Array.from(values, value => this.#encode(value));
        };
        await this.#batch(group(pushes), group(prepends), signal);
    }

    async batched(callback, {signal} = {}) {
        if (typeof callback !== "function") throw invalid("batched requires a callback");
        return inListLifetime(this, signal, async active => {
            const pushes = [], prepends = [];
            let collecting = true;
            const add = (group, value) => {
                if (!collecting) throw closed();
                group.push(this.#encode(value));
            };
            try {
                await beforeAbort(active, () => callback(Object.freeze({
                    push: value => add(pushes, value),
                    prepend: value => add(prepends, value),
                })));
            } finally {
                collecting = false;
            }
            await this.#batch(pushes, prepends, active);
        });
    }

    async *values({signal} = {}) {
        const snapshot = await this.getSlice({}, {signal});
        for (const value of snapshot) {
            checkAbort(signal);
            yield value;
        }
    }

    [Symbol.asyncIterator]() { return this.values(); }

    async load(source, {format = "json", strategy = "overwrite", signal} = {}) {
        const jsonl = interchange(format, strategy);
        return inListLifetime(this, signal, async active => {
            const bytes = await inputBytes(source, active);
            const {validate} = lists.get(this);
            if (validate !== undefined) {
                for (const value of JSON.parse(inspect_list_input(bytes, jsonl))) this.#decode(value);
            }
            await onList(this, active, (native, current) => abortable(current, cancel =>
                native.load(bytes, jsonl, strategy === "overwrite", cancel, current)));
        });
    }

    async dump({format = "json", sink, signal} = {}) {
        const jsonl = interchange(format);
        checkSink(sink);
        return inListLifetime(this, signal, async active => {
            const bytes = await onList(this, active, (native, current) =>
                abortable(current, cancel => native.dump(jsonl, cancel, current)));
            return publishDump(bytes, sink, active);
        });
    }
}

function queue(context, name) {
    if (name.length === 0) throw invalid("queue name must be nonempty");
    const result = new BeaverQueue();
    queues.set(result, {context, name});
    return result;
}

function onQueue(manager, signal, operation) {
    const {context, name} = queues.get(manager);
    return context.life.run(async () => {
        const active = combine(context.signal, signal);
        checkAbort(active);
        const native = context.handle.queue(name);
        try { return await operation(native, active); }
        finally { native.free(); }
    });
}

class BeaverQueue {
    get connection() { return new SqlConnection(queues.get(this).context); }

    async put(value, level, {signal} = {}) {
        const input = encode(value);
        const rank = priority(level);
        await onQueue(this, signal, (native, active) =>
            abortable(active, cancel => native.put(input, rank, cancel, active)));
    }

    async peek({signal} = {}) {
        const text = await onQueue(this, signal, (native, active) =>
            abortable(active, cancel => native.peek(cancel, active)));
        return text === undefined ? undefined : JSON.parse(text);
    }

    // An idle blocking get yields to the worker between engine polls, so the
    // storage gate stays free for other tasks in this worker.
    async get({block = true, timeoutMs, signal} = {}) {
        if (typeof block !== "boolean") throw invalid("block must be a boolean");
        const timeout = block ? queueTimeout(timeoutMs) : undefined;
        const text = await onQueue(this, signal, (native, active) =>
            abortable(active, cancel => native.get(block, timeout, cancel, active)));
        return JSON.parse(text);
    }

    async count({signal} = {}) {
        return onQueue(this, signal, (native, active) =>
            abortable(active, cancel => native.count(cancel, active)));
    }

    async clear({signal} = {}) {
        await onQueue(this, signal, (native, active) =>
            abortable(active, cancel => native.clear(cancel, active)));
    }

    async *values({signal} = {}) {
        const items = JSON.parse(await onQueue(this, signal, (native, active) =>
            abortable(active, cancel => native.snapshot(cancel, active))));
        for (const item of items) {
            checkAbort(signal);
            yield item;
        }
    }

    [Symbol.asyncIterator]() { return this.values(); }

    async load(source, {format = "json", strategy = "overwrite", signal} = {}) {
        const jsonl = interchange(format, strategy);
        return onQueue(this, signal, async (native, active) => {
            const bytes = await inputBytes(source, active);
            await abortable(active, cancel =>
                native.load(bytes, jsonl, strategy === "overwrite", cancel, active));
        });
    }

    async dump({format = "json", sink, signal} = {}) {
        const jsonl = interchange(format);
        checkSink(sink);
        return onQueue(this, signal, async (native, active) => {
            const bytes = await abortable(active, cancel => native.dump(jsonl, cancel, active));
            return publishDump(bytes, sink, active);
        });
    }
}

function blob(context, name) {
    if (name.length === 0) throw invalid("blob store name must be nonempty");
    const result = new BeaverBlob();
    blobs.set(result, {context, name});
    return result;
}

function onBlob(manager, signal, operation) {
    const {context, name} = blobs.get(manager);
    return context.life.run(async () => {
        const active = combine(context.signal, signal);
        checkAbort(active);
        const native = context.handle.blob(name);
        try { return await operation(native, active); }
        finally { native.free(); }
    });
}

function bytes(value, label) {
    if (value instanceof Uint8Array) return value;
    if (value instanceof ArrayBuffer) return new Uint8Array(value);
    if (ArrayBuffer.isView(value)) {
        return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
    }
    throw invalid(`${label} must be a Uint8Array, ArrayBuffer or typed array`);
}

class BeaverBlob {
    get connection() { return new SqlConnection(blobs.get(this).context); }

    async batched(callback, {signal} = {}) {
        if (typeof callback !== "function") throw invalid("batched requires a callback");
        return onBlob(this, signal, async (native, active) => {
            const rows = [];
            let collecting = true;
            try {
                await beforeAbort(active, () => callback(Object.freeze({
                    put(key, data, metadata) {
                        if (!collecting) throw closed();
                        rows.push([
                            string(key, "key"),
                            bytes(data, "data"),
                            metadata === undefined || metadata === null ? undefined : encode(metadata, true),
                        ]);
                    },
                })));
            } finally {
                collecting = false;
            }
            if (rows.length > 0) {
                await abortable(active, cancel => native.put_many(rows, cancel, active));
            }
        });
    }

    async put(key, data, metadata, {signal} = {}) {
        const name = string(key, "key");
        const payload = bytes(data, "data");
        const text = metadata === undefined || metadata === null ? undefined : encode(metadata);
        await onBlob(this, signal, (native, active) =>
            abortable(active, cancel => native.put(name, payload, text, cancel, active)));
    }

    async get(key, {signal} = {}) {
        return onBlob(this, signal, (native, active) =>
            abortable(active, cancel => native.get(string(key, "key"), cancel, active)));
    }

    async fetch(key, {signal} = {}) {
        const record = await onBlob(this, signal, (native, active) =>
            abortable(active, cancel => native.fetch(string(key, "key"), cancel, active)));
        return {
            key: record.key,
            data: record.data,
            metadata: record.metadata === null ? null : JSON.parse(record.metadata),
        };
    }

    async set(key, data, {signal} = {}) {
        await onBlob(this, signal, (native, active) => abortable(active, cancel =>
            native.set(string(key, "key"), bytes(data, "data"), cancel, active)));
    }

    async delete(key, {signal} = {}) {
        await onBlob(this, signal, (native, active) =>
            abortable(active, cancel => native.delete(string(key, "key"), cancel, active)));
    }

    async count({signal} = {}) {
        return onBlob(this, signal, (native, active) =>
            abortable(active, cancel => native.count(cancel, active)));
    }

    async contains(key, {signal} = {}) {
        return onBlob(this, signal, (native, active) =>
            abortable(active, cancel => native.contains(string(key, "key"), cancel, active)));
    }

    async clear({signal} = {}) {
        await onBlob(this, signal, (native, active) =>
            abortable(active, cancel => native.clear(cancel, active)));
    }

    async keys({signal} = {}) {
        return onBlob(this, signal, (native, active) =>
            abortable(active, cancel => native.keys(cancel, active)));
    }

    async items({signal} = {}) {
        return onBlob(this, signal, (native, active) =>
            abortable(active, cancel => native.items(cancel, active)));
    }

    async *[Symbol.asyncIterator]() {
        for (const key of await this.keys()) yield key;
    }

    async load(source, {format = "json", strategy = "overwrite", signal} = {}) {
        const jsonl = interchange(format, strategy);
        return onBlob(this, signal, async (native, active) => {
            const input = await inputBytes(source, active);
            await abortable(active, cancel =>
                native.load(input, jsonl, strategy === "overwrite", cancel, active));
        });
    }

    async dump({format = "json", payload = false, sink, signal} = {}) {
        const jsonl = interchange(format);
        checkSink(sink);
        return onBlob(this, signal, async (native, active) => {
            const bytes = await abortable(active, cancel =>
                native.dump(jsonl, Boolean(payload), cancel, active));
            return publishDump(bytes, sink, active);
        });
    }
}

function docs(context, name) {
    const value = string(name, "name");
    if (value.length === 0) throw invalid("document collection name must be nonempty");
    const result = new BeaverDocs();
    documents.set(result, {context, name: value});
    return result;
}

function onDocs(manager, signal, operation) {
    const {context, name} = documents.get(manager);
    return context.life.run(async () => {
        const active = combine(context.signal, signal);
        checkAbort(active);
        const native = context.handle.docs(name);
        try { return await operation(native, active); }
        finally { native.free(); }
    });
}

function documentId() {
    const bytes = crypto.getRandomValues(new Uint8Array(16));
    return Array.from(bytes, byte => byte.toString(16).padStart(2, "0")).join("");
}

function documentRecord(record) {
    return {id: record.id, body: JSON.parse(record.body)};
}

function documentList(values) {
    return values.map(documentRecord);
}

function documentFilters(where) {
    if (where === undefined || where === null) return "[]";
    if (!Array.isArray(where)) throw invalid("where must be an array of filters");
    return JSON.stringify(where.map(filter => {
        if (filter === null || typeof filter !== "object" || Array.isArray(filter)) {
            throw invalid("filters must be plain records");
        }
        const {path, operator, value} = filter;
        const field = string(path, "filter path");
        if (field.length === 0) throw invalid("filter path must be nonempty");
        if (typeof operator !== "string") throw invalid("filter operator must be a string");
        return {path: field, operator, value: JSON.parse(encode(value))};
    }));
}

function documentSort(sort) {
    if (sort === undefined || sort === null) return [];
    if (typeof sort !== "object" || Array.isArray(sort)) {
        throw invalid("sort must be an object of field orders");
    }
    return Object.entries(sort).map(([field, order]) => {
        const name = string(field, "sort field");
        if (name.length === 0) throw invalid("sort field must be nonempty");
        if (order !== "ASC" && order !== "DESC") {
            throw invalid("sort order must be ASC or DESC");
        }
        return [name, order];
    });
}

async function executeDocumentQuery(manager, {fts, on, fuzzy, where, sort, limit, offset}, signal) {
    const fields = on === undefined || on === null
        ? []
        : Array.from(on, field => {
            const name = string(field, "search field");
            if (name.length === 0) throw invalid("search fields must be nonempty");
            return name;
        });
    if (limit !== undefined && limit !== null) integer(limit, Number.MIN_SAFE_INTEGER, Number.MAX_SAFE_INTEGER, "limit");
    if (offset !== undefined && offset !== null) integer(offset, Number.MIN_SAFE_INTEGER, Number.MAX_SAFE_INTEGER, "offset");
    const filters = documentFilters(where);
    const orders = JSON.stringify(sort);
    const rows = await onDocs(manager, signal, (native, active) =>
        abortable(active, cancel => native.search(
            fts == null ? undefined : string(fts, "query"),
            fields,
            fuzzy == null ? undefined : string(fuzzy, "query"),
            filters,
            orders,
            limit,
            offset,
            cancel,
            active)));
    return rows.map(row => ({document: documentRecord(row), score: row.score}));
}

class DocumentQuery {
    #manager;
    #clauses = {where: [], sort: []};

    constructor(manager) { this.#manager = manager; }

    fts(query, on) {
        if (on != null && !Array.isArray(on)) throw invalid("on must be an array of search fields");
        this.#clauses.fts = query;
        this.#clauses.on = on;
        return this;
    }

    fuzzy(query) {
        this.#clauses.fuzzy = query;
        return this;
    }

    where(...filters) {
        this.#clauses.where.push(...filters);
        return this;
    }

    sort(orders) {
        this.#clauses.sort.push(...documentSort(orders));
        return this;
    }

    limit(value) {
        this.#clauses.limit = value;
        return this;
    }

    offset(value) {
        this.#clauses.offset = value;
        return this;
    }

    execute({signal} = {}) {
        return executeDocumentQuery(this.#manager, this.#clauses, signal);
    }

    then(resolve, reject) { return this.execute().then(resolve, reject); }

    async *[Symbol.asyncIterator]() { yield* await this.execute(); }
}

class BeaverDocs {
    get connection() { return new SqlConnection(documents.get(this).context); }

    async batched(callback, {signal} = {}) {
        if (typeof callback !== "function") throw invalid("batched requires a callback");
        return onDocs(this, signal, async (native, active) => {
            const rows = [];
            let collecting = true;
            try {
                await beforeAbort(active, () => callback(Object.freeze({
                    index(body, {id, fts = true, fuzzy = false} = {}) {
                        if (!collecting) throw closed();
                        if (typeof fts !== "boolean" || typeof fuzzy !== "boolean") {
                            throw invalid("fts and fuzzy must be booleans");
                        }
                        const key = id === undefined ? documentId() : string(id, "id");
                        rows.push([key, encode(body), fts, fuzzy]);
                        return {id: key, body};
                    },
                })));
            } finally {
                collecting = false;
            }
            if (rows.length > 0) {
                await abortable(active, cancel => native.index_many(encode(rows), cancel, active));
            }
        });
    }

    async index(body, {id, fts = true, fuzzy = false, signal} = {}) {
        if (typeof fts !== "boolean" || typeof fuzzy !== "boolean") {
            throw invalid("fts and fuzzy must be booleans");
        }
        const text = encode(body);
        const key = id === undefined ? documentId() : string(id, "id");
        await onDocs(this, signal, (native, active) =>
            abortable(active, cancel =>
                native.index(key, text, fts, fuzzy, cancel, active)));
        return {id: key, body};
    }

    async get(id, {signal} = {}) {
        const record = await onDocs(this, signal, (native, active) =>
            abortable(active, cancel => native.get(string(id, "id"), cancel, active)));
        return documentRecord(record);
    }

    async getMany(ids, {signal} = {}) {
        if (!Array.isArray(ids)) throw invalid("ids must be an array");
        const keys = Array.from(ids, id => string(id, "id"));
        const records = await onDocs(this, signal, (native, active) =>
            abortable(active, cancel => native.get_many(keys, cancel, active)));
        return documentList(records);
    }

    async drop(id, {signal} = {}) {
        await onDocs(this, signal, (native, active) =>
            abortable(active, cancel => native.drop(string(id, "id"), cancel, active)));
    }

    query() { return new DocumentQuery(this); }

    async search({query, on, fuzzy = false, where, sort, limit, offset, signal} = {}) {
        if (fuzzy !== undefined && typeof fuzzy !== "boolean") {
            throw invalid("fuzzy must be a boolean");
        }
        const fields = on === undefined || on === null
            ? []
            : Array.from(on, field => {
                const name = string(field, "search field");
                if (name.length === 0) throw invalid("search fields must be nonempty");
                return name;
            });
        if (limit !== undefined && limit !== null) integer(limit, Number.MIN_SAFE_INTEGER, Number.MAX_SAFE_INTEGER, "limit");
        if (offset !== undefined && offset !== null) integer(offset, Number.MIN_SAFE_INTEGER, Number.MAX_SAFE_INTEGER, "offset");
        const text = query === undefined || query === null ? undefined : string(query, "query");
        const filters = documentFilters(where);
        const orders = JSON.stringify(documentSort(sort));
        const rows = await onDocs(this, signal, (native, active) =>
            abortable(active, cancel => native.search(
                fuzzy ? undefined : text,
                fields,
                fuzzy ? text : undefined,
                filters,
                orders,
                limit,
                offset,
                cancel,
                active)));
        return rows.map(row => ({
            document: documentRecord(row),
            score: row.score,
        }));
    }

    async count({signal} = {}) {
        return onDocs(this, signal, (native, active) =>
            abortable(active, cancel => native.count(cancel, active)));
    }

    async clear({signal} = {}) {
        await onDocs(this, signal, (native, active) =>
            abortable(active, cancel => native.clear(cancel, active)));
    }

    async snapshot({signal} = {}) {
        const records = await onDocs(this, signal, (native, active) =>
            abortable(active, cancel => native.snapshot(cancel, active)));
        return documentList(records);
    }

    async *[Symbol.asyncIterator]() {
        for (const document of await this.snapshot()) yield document;
    }

    async load(source, {format = "json", strategy = "overwrite", signal} = {}) {
        const jsonl = interchange(format, strategy);
        return onDocs(this, signal, async (native, active) => {
            const input = await inputBytes(source, active);
            await abortable(active, cancel =>
                native.load(input, jsonl, strategy === "overwrite", cancel, active));
        });
    }

    async dump({format = "json", sink, signal} = {}) {
        const jsonl = interchange(format);
        checkSink(sink);
        return onDocs(this, signal, async (native, active) => {
            const bytes = await abortable(active, cancel => native.dump(jsonl, cancel, active));
            return publishDump(bytes, sink, active);
        });
    }
}

function sketchName(name) {
    const value = string(name, "name");
    if (value.length === 0) throw invalid("sketch name must be nonempty");
    return value;
}

function probability(value, label) {
    if (typeof value !== "number" || !Number.isFinite(value) || value <= 0 || value >= 1) {
        throw invalid(`${label} must be a finite probability between 0 and 1`);
    }
    return value;
}

function sketchOptions(options = {}) {
    if (options === null || typeof options !== "object" || Array.isArray(options)) {
        throw invalid("sketch options must be an object");
    }
    const {capacity, membership, count, errorRate, encoding = "raw", flushEvery} = options;
    if (encoding !== "raw" && encoding !== "json") {
        throw invalid(`unknown sketch encoding ${JSON.stringify(encoding)}: use raw or json`);
    }
    let dials = {
        membership: membership === undefined ? undefined : probability(membership, "membership"),
        count: count === undefined ? undefined : probability(count, "count"),
    };
    if (errorRate !== undefined) {
        if (membership !== undefined || count !== undefined) {
            throw invalid("pass either errorRate or membership and count, not both");
        }
        const both = probability(errorRate, "errorRate");
        dials = {membership: both, count: both};
    }
    return {
        capacity: capacity === undefined ? undefined
            : integer(capacity, 1, Number.MAX_SAFE_INTEGER, "capacity"),
        ...dials,
        encoding,
        flushEvery: flushEvery === undefined ? undefined
            : integer(flushEvery, 1, Number.MAX_SAFE_INTEGER, "flushEvery"),
    };
}

function sketch(context, name, options) {
    const result = new BeaverSketch();
    sketches.set(result, {context, name: sketchName(name), options: sketchOptions(options)});
    return result;
}

function onSketch(manager, signal, operation) {
    const {context, name, options} = sketches.get(manager);
    return context.life.run(async () => {
        const active = combine(context.signal, signal);
        checkAbort(active);
        const native = context.handle.sketch(
            name, options.capacity, options.membership, options.count, options.encoding,
            options.flushEvery);
        try { return await operation(native, active); }
        finally { native.free(); }
    });
}

function sketchItem(manager, item) {
    const {name, options} = sketches.get(manager);
    if (options.encoding === "json") return new TextEncoder().encode(encode(item, true));
    if (typeof item === "string") return new TextEncoder().encode(string(item, "item"));
    if (item instanceof Uint8Array || item instanceof ArrayBuffer || ArrayBuffer.isView(item)) {
        return bytes(item, "item");
    }
    const type = item === null ? "null" : typeof item;
    throw invalid(`sketch ${JSON.stringify(name)} hashes raw bytes; create it with encoding "json" to add ${type}`);
}

function sketchStats(raw) {
    return {
        exists: Boolean(raw.exists),
        bytes: raw.bytes,
        pending: raw.pending,
        revision: raw.revision,
        saturated: Boolean(raw.saturated),
        capacity: raw.capacity,
        encoding: raw.encoding === 2 ? "json" : "raw",
        bloom: {
            bits: raw.bits,
            k: raw.probes,
            fill: raw.fill,
            fp_at_capacity: raw.false_positive_rate,
            membership_error: raw.membership_error,
        },
        hll: {
            p: raw.precision,
            m: raw.registers,
            error: raw.count_error,
            estimate: raw.estimate,
        },
    };
}

class BeaverSketch {
    get connection() { return new SqlConnection(sketches.get(this).context); }

    async batched(callback, {signal} = {}) {
        if (typeof callback !== "function") throw invalid("batched requires a callback");
        const manager = this;
        return onSketch(this, signal, async (native, active) => {
            const items = [];
            let collecting = true;
            try {
                await beforeAbort(active, () => callback(Object.freeze({
                    add(item) {
                        if (!collecting) throw closed();
                        items.push(sketchItem(manager, item));
                    },
                })));
            } finally {
                collecting = false;
            }
            if (items.length > 0) {
                await abortable(active, cancel => native.add_many(items, cancel, active));
            }
        });
    }

    async add(item, {signal} = {}) {
        const payload = sketchItem(this, item);
        await onSketch(this, signal, (native, active) =>
            abortable(active, cancel => native.add(payload, cancel, active)));
    }

    async addMany(items, {signal} = {}) {
        if (!Array.isArray(items)) throw invalid("items must be an array");
        const payloads = Array.from(items, item => sketchItem(this, item));
        await onSketch(this, signal, (native, active) =>
            abortable(active, cancel => native.add_many(payloads, cancel, active)));
    }

    async contains(item, {cached = false, signal} = {}) {
        if (typeof cached !== "boolean") throw invalid("cached must be a boolean");
        const payload = sketchItem(this, item);
        return onSketch(this, signal, (native, active) =>
            abortable(active, cancel => native.contains(payload, cached, cancel, active)));
    }

    async containsMany(items, {cached = false, signal} = {}) {
        if (!Array.isArray(items)) throw invalid("items must be an array");
        if (typeof cached !== "boolean") throw invalid("cached must be a boolean");
        const payloads = Array.from(items, item => sketchItem(this, item));
        return onSketch(this, signal, (native, active) =>
            abortable(active, cancel => native.contains_many(payloads, cached, cancel, active)));
    }

    async count({signal} = {}) {
        return onSketch(this, signal, (native, active) =>
            abortable(active, cancel => native.count(cancel, active)));
    }

    async stats({signal} = {}) {
        const raw = await onSketch(this, signal, (native, active) =>
            abortable(active, cancel => native.stats(cancel, active)));
        return sketchStats(JSON.parse(raw));
    }

    async merge(other, {signal} = {}) {
        const target = sketches.get(this);
        const peer = sketches.get(other);
        if (peer === undefined) throw invalid("merge requires another sketch");
        if (peer.context !== target.context) {
            throw invalid("two sketches from different databases cannot be merged");
        }
        await onSketch(this, signal, async (native, active) => {
            const handle = peer.context.handle.sketch(
                peer.name, peer.options.capacity, peer.options.membership, peer.options.count,
                peer.options.encoding, peer.options.flushEvery);
            try {
                await abortable(active, cancel => native.merge(handle, cancel, active));
            } finally {
                handle.free();
            }
        });
    }

    async flush({signal} = {}) {
        await onSketch(this, signal, (native, active) =>
            abortable(active, cancel => native.flush(cancel, active)));
    }

    async clear({signal} = {}) {
        await onSketch(this, signal, (native, active) =>
            abortable(active, cancel => native.clear(cancel, active)));
    }

    async toBytes({signal} = {}) {
        return onSketch(this, signal, (native, active) =>
            abortable(active, cancel => native.bytes(cancel, active)));
    }
}

function vectorName(name) {
    const value = string(name, "name");
    if (value.length === 0) throw invalid("vector collection name must be nonempty");
    return value;
}

function vectorOptions(options = {}) {
    if (options === null || typeof options !== "object" || Array.isArray(options)) {
        throw invalid("vector options must be an object");
    }
    const {dim, metric, exactBytes} = options;
    if (metric !== undefined) {
        string(metric, "metric");
        const known = ["euclid", "euclidean", "l2", "cosine", "cos", "ip", "inner", "dot"];
        if (!known.includes(metric)) throw invalid(`unknown vector metric ${JSON.stringify(metric)}`);
    }
    return {
        dim: dim === undefined ? undefined : integer(dim, 1, 1_000_000, "dim"),
        metric,
        exactBytes: exactBytes === undefined ? undefined : integer(exactBytes, 0, Number.MAX_SAFE_INTEGER, "exactBytes"),
    };
}

function vectorValues(value, label) {
    if (!Array.isArray(value) && !ArrayBuffer.isView(value)) {
        throw invalid(`${label} must be an array of numbers`);
    }
    const values = Float32Array.from(value);
    for (const item of values) {
        if (!Number.isFinite(item)) throw invalid(`${label} must contain finite numbers`);
    }
    return values;
}

function vectors(context, name, options) {
    const result = new BeaverVectors();
    vectorManagers.set(result, {context, name: vectorName(name), options: vectorOptions(options)});
    return result;
}

function onVectors(manager, signal, operation) {
    const {context, name, options} = vectorManagers.get(manager);
    return context.life.run(async () => {
        const active = combine(context.signal, signal);
        checkAbort(active);
        const native = context.handle.vectors(name, options.dim, options.metric, options.exactBytes);
        try { return await operation(native, active); }
        finally { native.free(); }
    });
}

class BeaverVectors {
    get connection() { return new SqlConnection(vectorManagers.get(this).context); }

    async set(id, vector, metadata, {signal} = {}) {
        const key = string(id, "id");
        if (key.length === 0) throw invalid("id must be nonempty");
        const values = vectorValues(vector, "vector");
        const meta = metadata === undefined || metadata === null ? undefined : encode(metadata, true);
        await onVectors(this, signal, (native, active) =>
            abortable(active, cancel => native.set(key, values, meta, cancel, active)));
    }

    async get(id, {signal} = {}) {
        const raw = await onVectors(this, signal, (native, active) =>
            abortable(active, cancel => native.get(string(id, "id"), cancel, active)));
        return JSON.parse(raw);
    }

    async delete(id, {signal} = {}) {
        await onVectors(this, signal, (native, active) =>
            abortable(active, cancel => native.delete(string(id, "id"), cancel, active)));
    }

    async count({signal} = {}) {
        return onVectors(this, signal, (native, active) =>
            abortable(active, cancel => native.count(cancel, active)));
    }

    async clear({signal} = {}) {
        await onVectors(this, signal, (native, active) =>
            abortable(active, cancel => native.clear(cancel, active)));
    }

    async near(query, {k = 10, recall, exact = false, candidateIds, filters, signal} = {}) {
        const values = vectorValues(query, "query");
        const count = integer(k, 1, 1_000_000, "k");
        if (recall !== undefined && (typeof recall !== "number" || !(recall > 0 && recall <= 1))) {
            throw invalid("recall must be in (0, 1]");
        }
        if (typeof exact !== "boolean") throw invalid("exact must be a boolean");
        let ids;
        if (candidateIds != null) {
            if (!Array.isArray(candidateIds)) throw invalid("candidateIds must be an array");
            ids = Array.from(candidateIds, id => string(id, "candidate id"));
        }
        const predicates = documentFilters(filters);
        const raw = await onVectors(this, signal, (native, active) =>
            abortable(active, cancel => native.near(values, count, recall, exact, ids, predicates, cancel, active)));
        return JSON.parse(raw);
    }

    async calibrate({k = 10, samples = 32, signal} = {}) {
        const count = integer(k, 1, 1_000_000, "k");
        const measured = integer(samples, 1, 1_000_000, "samples");
        const raw = await onVectors(this, signal, (native, active) =>
            abortable(active, cancel => native.calibrate(count, measured, cancel, active)));
        return JSON.parse(raw);
    }

    async createIndex({signal} = {}) {
        const raw = await onVectors(this, signal, (native, active) =>
            abortable(active, cancel => native.create_index(cancel, active)));
        return JSON.parse(raw);
    }

    async rebuild({signal} = {}) {
        const raw = await onVectors(this, signal, (native, active) =>
            abortable(active, cancel => native.rebuild(cancel, active)));
        return JSON.parse(raw);
    }

    async config({signal} = {}) {
        const raw = await onVectors(this, signal, (native, active) =>
            abortable(active, cancel => native.config(cancel, active)));
        return JSON.parse(raw);
    }

    async stats({signal} = {}) {
        const raw = await onVectors(this, signal, (native, active) =>
            abortable(active, cancel => native.stats(cancel, active)));
        return JSON.parse(raw);
    }
}

function logName(name) {
    const value = string(name, "name");
    if (value.length === 0) throw invalid("log name must be nonempty");
    return value;
}

function logFields(indexed) {
    if (indexed === undefined || indexed === null) return [];
    if (!Array.isArray(indexed)) throw invalid("indexed must be an array of field names");
    return Array.from(indexed, field => {
        const name = string(field, "indexed field");
        if (name.length === 0) throw invalid("indexed field names must be nonempty");
        return name;
    });
}

function logTimestamp(value) {
    if (value === undefined || value === null || value === 0) return undefined;
    if (typeof value !== "number" || !Number.isFinite(value)) {
        throw invalid("timestamp must be a finite number");
    }
    return value;
}

function logBound(value, label) {
    if (value === undefined || value === null) return undefined;
    if (typeof value !== "number" || !Number.isFinite(value)) {
        throw invalid(`${label} must be a finite number`);
    }
    return value;
}

// Filters travel as plain records with a portable JSON value, the same
// contract the engine gives Python through json.dumps.
function logFilters(where) {
    if (where === undefined || where === null) return "[]";
    if (!Array.isArray(where)) throw invalid("where must be an array of filters");
    return JSON.stringify(where.map(filter => {
        if (filter === null || typeof filter !== "object" || Array.isArray(filter)) {
            throw invalid("filters must be plain records");
        }
        const {path, operator, value} = filter;
        const field = string(path, "filter path");
        if (field.length === 0) throw invalid("filter path must be nonempty");
        if (typeof operator !== "string") throw invalid("filter operator must be a string");
        return {path: field, operator, value: JSON.parse(encode(value))};
    }));
}

function log(context, name, {indexed} = {}) {
    const result = new BeaverLog();
    logs.set(result, {context, name: logName(name), indexed: logFields(indexed)});
    return result;
}

function onLog(manager, signal, operation) {
    const {context, name, indexed} = logs.get(manager);
    return context.life.run(async () => {
        const active = combine(context.signal, signal);
        checkAbort(active);
        const native = context.handle.log(name, indexed);
        try { return await operation(native, active); }
        finally { native.free(); }
    });
}

function logEntry(row) {
    return {timestamp: row.timestamp, data: JSON.parse(row.data)};
}

class BeaverLog {
    get connection() { return new SqlConnection(logs.get(this).context); }

    async log(data, timestamp, {signal} = {}) {
        const text = encode(data);
        const at = logTimestamp(timestamp);
        await onLog(this, signal, (native, active) =>
            abortable(active, cancel => native.append(text, at, cancel, active)));
    }

    async range({start, end, limit, offset, order = "ASC", where, signal} = {}) {
        const from = logBound(start, "start");
        const to = logBound(end, "end");
        if (limit !== undefined) integer(limit, 0, Number.MAX_SAFE_INTEGER, "limit");
        if (offset !== undefined) integer(offset, 0, Number.MAX_SAFE_INTEGER, "offset");
        if (typeof order !== "string") throw invalid("order must be a string");
        const filters = logFilters(where);
        const text = await onLog(this, signal, (native, active) =>
            abortable(active, cancel => native.range(from, to, limit, offset, order, filters, cancel, active)));
        return JSON.parse(text).map(logEntry);
    }

    async indexes({signal} = {}) {
        const text = await onLog(this, signal, (native, active) =>
            abortable(active, cancel => native.indexes(cancel, active)));
        return JSON.parse(text);
    }

    async explain(where, {signal} = {}) {
        const filters = logFilters(where);
        const text = await onLog(this, signal, (native, active) =>
            abortable(active, cancel => native.explain(filters, cancel, active)));
        return JSON.parse(text);
    }

    async reindex(fields, {signal} = {}) {
        const names = fields === undefined || fields === null ? [] : logFields(fields);
        return onLog(this, signal, (native, active) =>
            abortable(active, cancel => native.reindex(names, cancel, active)));
    }

    async count({signal} = {}) {
        return onLog(this, signal, (native, active) =>
            abortable(active, cancel => native.count(cancel, active)));
    }

    async clear({signal} = {}) {
        await onLog(this, signal, (native, active) =>
            abortable(active, cancel => native.clear(cancel, active)));
    }

    // The cursor fixes its boundary on the first next() and only yields
    // entries newer than it; breaking the loop cancels the pending wait.
    async *live({pollIntervalMs = 100, signal} = {}) {
        if (typeof pollIntervalMs !== "number" || !Number.isFinite(pollIntervalMs) || pollIntervalMs < 0) {
            throw invalid("pollIntervalMs must be a non-negative finite number");
        }
        const {context, name, indexed} = logs.get(this);
        const active = combine(context.signal, signal);
        checkAbort(active);
        const native = await context.life.run(() => context.handle.log(name, indexed));
        let cursor;
        try {
            cursor = native.live(pollIntervalMs);
        } catch (error) {
            native.free();
            throw error;
        }
        try {
            while (true) {
                const text = await context.life.run(() =>
                    abortable(active, cancel => cursor.next(cancel, active)));
                if (text === undefined) return;
                yield logEntry(JSON.parse(text));
            }
        } finally {
            cursor.cancel();
            cursor.free();
            native.free();
        }
    }

    async batched(callback, {signal} = {}) {
        if (typeof callback !== "function") throw invalid("batched requires a callback");
        return onLog(this, signal, async (native, active) => {
            const entries = [];
            let collecting = true;
            const add = (data, timestamp) => {
                if (!collecting) throw closed();
                entries.push([encode(data), logTimestamp(timestamp) ?? null]);
            };
            try {
                await beforeAbort(active, () => callback(Object.freeze({log: add})));
            } finally {
                collecting = false;
            }
            await abortable(active, cancel =>
                native.append_batch(JSON.stringify(entries), cancel, active));
        });
    }

    async load(source, {format = "json", strategy = "overwrite", signal} = {}) {
        const jsonl = interchange(format, strategy);
        return onLog(this, signal, async (native, active) => {
            const bytes = await inputBytes(source, active);
            await abortable(active, cancel =>
                native.load(bytes, jsonl, strategy === "overwrite", cancel, active));
        });
    }

    async dump({format = "json", sink, signal} = {}) {
        const jsonl = interchange(format);
        checkSink(sink);
        return onLog(this, signal, async (native, active) => {
            const bytes = await abortable(active, cancel => native.dump(jsonl, cancel, active));
            return publishDump(bytes, sink, active);
        });
    }
}
