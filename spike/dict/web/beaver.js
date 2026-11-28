import init, { install_opfs, open_db } from "./pkg/beaver_dict.js";

let runtime;
let opfs;
const dictionaries = new WeakMap();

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

function encode(value) {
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

// Every callback scope owns its handles and drains its active calls before
// closing. The database uses the same lifetime mechanism for close().
class Lifetime {
    controller = new AbortController();
    handles = new Set();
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

    async release() {
        this.accepting = false;
        this.controller.abort();
        await Promise.allSettled(this.pending);
        for (const handle of this.handles) handle.free();
        this.handles.clear();
    }
}

function dictionary(context, name, handle) {
    const result = new Dictionary();
    dictionaries.set(result, {context, name, handle});
    return result;
}

class Scope {
    #context;
    constructor(context) { this.#context = context; }

    dict(name) { return dictionary(this.#context, string(name, "name")); }

    async encryptedDict(name, secret, options) {
        return encrypted(this.#context, name, secret, options);
    }

    use(dict) {
        const source = dictionaries.get(dict);
        const context = this.#context;
        let ancestor = context;
        while (ancestor && ancestor !== source?.context) ancestor = ancestor.parent;
        if (!ancestor) throw invalid("dictionary must belong to this database or an ancestor scope");
        if (!context.life.accepting || !ancestor.life.accepting) throw closed();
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
        const scope = new Scope({parent, handle, life, signal: active});
        let committing = false;
        try {
            const result = await beforeAbort(active, () => callback(scope));
            life.accepting = false;
            await beforeAbort(active, () => Promise.all(life.pending));
            checkAbort(active);
            committing = true;
            await handle.finish(true);
            return result;
        } catch (error) {
            await life.release();
            if (!committing) {
                try { await handle.finish(false); }
                catch (rollback) {
                    if (rollback.code !== "SESSION_CLOSED") {
                        throw new AggregateError([error, rollback], "transaction rollback failed");
                    }
                }
            }
            throw error;
        } finally {
            await life.release();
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
        if (this.#path !== ":memory:") {
            opfs ??= install_opfs().catch(error => { opfs = undefined; throw error; });
            await opfs;
        }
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
            await context.life.release();
            context.handle.free();
        })();
        try { await this.#closing; }
        finally { this.#closing = undefined; }
    }

    #current() {
        if (!this.#context) throw closed();
        return this.#context;
    }

    dict(name) { return dictionary(this.#current(), string(name, "name")); }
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
            let bytes;
            if (typeof source === "string") bytes = new TextEncoder().encode(string(source, "input"));
            else if (source instanceof Uint8Array) bytes = new Uint8Array(source);
            else if (source instanceof Blob) bytes = new Uint8Array(
                await beforeAbort(active, () => source.arrayBuffer()));
            else throw invalid("load requires UTF-8 text, a Uint8Array or a Blob");
            await abortable(active, cancel => native.load(bytes, jsonl, strategy === "overwrite", cancel, active));
        });
    }

    async dump({format = "json", sink, signal} = {}) {
        const jsonl = interchange(format);
        if (sink !== undefined && !(sink instanceof FileSystemFileHandle)) {
            throw invalid("dump sink must be a FileSystemFileHandle");
        }
        return onDictionary(this, signal, async (native, active) => {
            const bytes = await abortable(active, cancel => native.dump(jsonl, cancel, active));
            checkAbort(active);
            if (sink === undefined) return new TextDecoder().decode(bytes);
            const output = await sink.createWritable();
            try {
                checkAbort(active);
                await output.write(bytes);
                checkAbort(active);
                await output.close();
            } catch (error) {
                try { await output.abort(); } catch { /* Preserve the original error. */ }
                throw error;
            }
        });
    }
}
