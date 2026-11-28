// Import in a dedicated module Worker. The worker owns the OPFS access handles.
import init, { open_db } from "./pkg/beaver_dict.js";

export class AsyncBeaverDB {
    constructor(path) { this.path = path; }

    async connect() {
        await init();
        this.handle ??= await open_db(this.path);
        return this;
    }

    async close() {
        this.handle?.free();
        this.handle = undefined;
    }

    dict(name) { return new Dictionary(this, name); }

    async transaction(callback, {write = true} = {}) {
        if (this.tx) return callback(this);
        const tx = await this.handle.session(write);
        const scope = Object.create(this);
        scope.tx = tx;
        try {
            const result = await callback(scope);
            await tx.finish(true);
            return result;
        } catch (err) {
            // A failed commit already released its lease.
            try { await tx.finish(false); } catch {}
            throw err;
        } finally {
            tx.free();
        }
    }

    async call(...args) {
        if (this.tx) return this.tx.call(...args);
        const session = await this.handle.session(undefined);
        try { return await session.call(...args); }
        finally {
            await session.finish(false);
            session.free();
        }
    }
}

class Dictionary {
    constructor(db, name) { this.db = db; this.name = name; }

    async call(op, key = "", value = null, ttl) {
        if (typeof key !== "string") throw new TypeError("key must be a string");
        return JSON.parse(await this.db.call(op, this.name, key, JSON.stringify(value), ttl));
    }

    async set(key, value, ttl_seconds) { await this.call("set", key, value, ttl_seconds); }
    async get(key) { return this.call("get", key); }
    async fetch(key, fallback = null) { return this.call("fetch", key, fallback); }
    async pop(key, fallback = null) { return this.call("pop", key, fallback); }
    async count() { return this.call("count"); }
    async contains(key) { return this.call("contains", key); }
    async delete(key) { await this.call("delete", key); }
    async clear() { await this.call("clear"); }
    async batched(callback) {
        const entries = [];
        await callback({set(key, value, ttl = null) {
            if (typeof key !== "string") throw new TypeError("key must be a string");
            entries.push([key, structuredClone(value), ttl]);
        }});
        await this.call("batch", "", entries);
    }

    async *items() { yield* await this.call("items"); }
    async *keys() { for await (const [k] of this.items()) yield k; }
    async *values() { for await (const [, v] of this.items()) yield v; }
    [Symbol.asyncIterator]() { return this.keys(); }
}
