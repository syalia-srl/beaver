// Async HTTP client for a running beaver 3.0 server.
//
// This entry point imports no WASM, OPFS or worker code: it works in a modern
// browser and in Node with the platform's `fetch`. The operation tables mirror
// `beaver.api.DICT_OPERATIONS`, `LIST_OPERATIONS` and `QUEUE_OPERATIONS`; every
// request travels through one transport. Methods that have no wire operation
// refuse locally with `LocalOnlyError` and never touch the network.

const DICT_OPERATIONS = Object.freeze({
    clear: {method: "POST", path: "/clear"},
    count: {method: "GET", path: "/count"},
    contains: {method: "GET", path: "/{key}/contains", path_fields: ["key"]},
    delete: {method: "DELETE", path: "/{key}", path_fields: ["key"]},
    fetch: {
        method: "GET",
        path: "/{key}/fetch",
        path_fields: ["key"],
        query_fields: ["default"],
    },
    get: {method: "GET", path: "/{key}", path_fields: ["key"]},
    pop: {
        method: "POST",
        path: "/{key}/pop",
        path_fields: ["key"],
        body_fields: ["default"],
    },
    set: {
        method: "PUT",
        path: "/{key}",
        path_fields: ["key"],
        body_fields: ["value", "ttl_seconds"],
    },
});

const LIST_OPERATIONS = Object.freeze({
    clear: {method: "POST", path: "/clear"},
    contains: {method: "GET", path: "/contains", query_fields: ["value"]},
    count: {method: "GET", path: "/count"},
    delete: {method: "DELETE", path: "/item/{index}", path_fields: ["index"]},
    deque: {method: "POST", path: "/deque"},
    get: {method: "GET", path: "/item/{index}", path_fields: ["index"]},
    insert: {
        method: "POST",
        path: "/insert/{index}",
        path_fields: ["index"],
        body_fields: ["value"],
    },
    pop: {method: "POST", path: "/pop"},
    prepend: {method: "POST", path: "/prepend", body_fields: ["value"]},
    push: {method: "POST", path: "/push", body_fields: ["value"]},
    set: {
        method: "PUT",
        path: "/item/{index}",
        path_fields: ["index"],
        body_fields: ["value"],
    },
});

const QUEUE_OPERATIONS = Object.freeze({
    clear: {method: "POST", path: "/clear"},
    count: {method: "GET", path: "/count"},
    get: {method: "POST", path: "/get", body_fields: ["block", "timeout"]},
    peek: {method: "GET", path: "/peek"},
    put: {method: "POST", path: "/put", body_fields: ["data", "priority"]},
});

const DICT_LOCAL_ONLY = Object.freeze({
    keys: "dict.keys() is only available on local databases (no streaming on the wire yet)",
    values: "dict.values() is only available on local databases",
    items: "dict.items() is only available on local databases",
    dump: "dict.dump() is only available on local databases (no chunked transfer yet)",
    load: "dict.load() is only available on local databases (no chunked transfer yet)",
    batched: "dict.batched() is only available on local databases (transactional session cannot cross HTTP)",
});

const LIST_LOCAL_ONLY = Object.freeze({
    batched: "list.batched() is only available on local databases (transactional session cannot cross HTTP)",
    dump: "list.dump() is only available on local databases (no chunked transfer yet)",
    load: "list.load() is only available on local databases (no chunked transfer yet)",
});

const QUEUE_LOCAL_ONLY = Object.freeze({
    dump: "queue.dump() is only available on local databases (no chunked transfer yet)",
    load: "queue.load() is only available on local databases (no chunked transfer yet)",
});

// The server envelope's `error` is the Python class name. Each known class
// becomes a distinct JavaScript type; an unknown class stays a plain
// BeaverRemoteError, so the client never guesses.
export class BeaverRemoteError extends Error {
    constructor(message, {code = "REMOTE_ERROR", status, detail, cause} = {}) {
        super(message, cause === undefined ? undefined : {cause});
        this.name = "BeaverRemoteError";
        this.code = code;
        this.status = status;
        this.detail = detail ?? null;
    }
}

export class AuthenticationError extends BeaverRemoteError {
    constructor(message, options) {
        super(message, options);
        this.name = "AuthenticationError";
    }
}

export class PermissionError extends BeaverRemoteError {
    constructor(message, options) {
        super(message, options);
        this.name = "PermissionError";
    }
}

export class ReadOnlyError extends BeaverRemoteError {
    constructor(message, options) {
        super(message, options);
        this.name = "ReadOnlyError";
    }
}

export class KeyNotFoundError extends BeaverRemoteError {
    constructor(message, options) {
        super(message, options);
        this.name = "KeyNotFoundError";
    }
}

export class RemoteValueError extends BeaverRemoteError {
    constructor(message, options) {
        super(message, options);
        this.name = "RemoteValueError";
    }
}

export class RemoteTimeoutError extends BeaverRemoteError {
    constructor(message, options) {
        super(message, options);
        this.name = "RemoteTimeoutError";
    }
}

export class SessionClosedError extends BeaverRemoteError {
    constructor(message, options) {
        super(message, options);
        this.name = "SessionClosedError";
    }
}

export class LocalOnlyError extends Error {
    constructor(message) {
        super(message);
        this.name = "LocalOnlyError";
    }
}

const ERROR_TYPES = Object.freeze({
    AuthError: AuthenticationError,
    PermissionError,
    BeaverReadOnlyError: ReadOnlyError,
    KeyError: KeyNotFoundError,
    ValueError: RemoteValueError,
    TypeError: RemoteValueError,
    ValidationError: RemoteValueError,
    TimeoutError: RemoteTimeoutError,
    SessionClosedError,
});

function remoteError(status, text) {
    let envelope;
    try {
        envelope = JSON.parse(text);
    } catch {
        envelope = undefined;
    }
    if (envelope === null || typeof envelope !== "object" ||
        typeof envelope.error !== "string" || typeof envelope.message !== "string") {
        return new BeaverRemoteError(`${status} ${text}`, {
            code: "HTTP_ERROR",
            status,
        });
    }
    const Type = ERROR_TYPES[envelope.error] ?? BeaverRemoteError;
    return new Type(envelope.message, {
        code: envelope.error,
        status,
        detail: envelope.detail,
    });
}

// RFC 3986: encodeURIComponent leaves !'()* alone, and Python's quote(safe="")
// escapes them. Matching it keeps a key or name byte-identical on both sides.
function component(value) {
    return encodeURIComponent(value).replace(
        /[!'()*]/g,
        character => `%${character.charCodeAt(0).toString(16).toUpperCase()}`,
    );
}

function argument(value, label) {
    if (typeof value !== "string") throw new TypeError(`${label} must be a string`);
    return value;
}

function integer(value, label) {
    if (!Number.isInteger(value)) throw new TypeError(`${label} must be an integer`);
    return value;
}

function combine(...signals) {
    const present = signals.filter(signal => signal !== undefined && signal !== null);
    if (present.length === 0) return undefined;
    if (present.length === 1) return present[0];
    return AbortSignal.any(present);
}

function baseUrl(value) {
    if (typeof value !== "string" || value.length === 0) {
        throw new TypeError("baseUrl must be a non-empty string");
    }
    let url;
    try {
        url = new URL(value);
    } catch {
        throw new TypeError("baseUrl must be an absolute HTTP(S) URL");
    }
    if (url.protocol !== "http:" && url.protocol !== "https:") {
        throw new TypeError("baseUrl must be an absolute HTTP(S) URL");
    }
    if (url.search || url.hash) {
        throw new TypeError("baseUrl must not carry a query or fragment");
    }
    return url.href.replace(/\/+$/, "");
}

class Transport {
    #base;
    #headers;
    #fetch;
    #signal;

    constructor(base, {apiKey, headers = {}, fetch = globalThis.fetch, signal} = {}) {
        if (typeof fetch !== "function") {
            throw new TypeError("fetch is not available; pass one in the connect options");
        }
        this.#base = base;
        this.#headers = {...headers};
        if (apiKey) this.#headers.Authorization = `Bearer ${apiKey}`;
        this.#fetch = fetch;
        this.#signal = signal;
    }

    async request(method, path, {body, query, headers, signal} = {}) {
        const search = [];
        for (const [field, value] of Object.entries(query ?? {})) {
            if (value === undefined) continue;
            search.push(`${component(field)}=${component(JSON.stringify(value))}`);
        }
        const suffix = search.length ? `?${search.join("&")}` : "";
        const requestHeaders = {
            Accept: "application/json",
            ...this.#headers,
            ...headers,
        };
        const init = {
            method,
            headers: requestHeaders,
            signal: combine(this.#signal, signal),
        };
        if (body !== undefined) {
            requestHeaders["Content-Type"] = "application/json";
            init.body = JSON.stringify(body);
        }

        const response = await this.#fetch(`${this.#base}${path}${suffix}`, init);
        const text = await response.text();
        if (!response.ok) throw remoteError(response.status, text);
        if (text.length === 0) return undefined;
        try {
            return JSON.parse(text);
        } catch (cause) {
            throw new BeaverRemoteError("server returned invalid JSON", {
                code: "PROTOCOL_ERROR",
                status: response.status,
                cause,
            });
        }
    }

    send(operations, family, operation, name, {
        key,
        index,
        body,
        query,
        headers,
        signal,
    } = {}) {
        const entry = operations[operation];
        if (entry === undefined) throw new TypeError(`unknown ${family} operation: ${operation}`);
        let path = entry.path;
        if (entry.path_fields?.includes("key")) {
            path = path.replace("{key}", component(argument(key, "key")));
        }
        if (entry.path_fields?.includes("index")) {
            path = path.replace("{index}", String(integer(index, "index")));
        }
        return this.request(entry.method, `/${family}/${component(argument(name, "name"))}${path}`, {
            body,
            query,
            headers,
            signal,
        });
    }
}

export class RemoteDict {
    #transport;
    #name;
    #headers;

    constructor(transport, name, {secret} = {}) {
        this.#transport = transport;
        this.#name = name;
        this.#headers = secret == null ? undefined : {"X-Beaver-Secret": secret};
    }

    #request(operation, options) {
        return this.#transport.send(
            DICT_OPERATIONS,
            "dicts",
            operation,
            this.#name,
            {...options, headers: {...this.#headers, ...options?.headers}},
        );
    }

    async set(key, value, ttlSeconds = null, {signal} = {}) {
        await this.#request("set", {
            key,
            body: {value, ttl_seconds: ttlSeconds ?? null},
            signal,
        });
    }

    async get(key, {signal} = {}) {
        return this.#request("get", {key, signal});
    }

    async delete(key, {signal} = {}) {
        await this.#request("delete", {key, signal});
    }

    async fetch(key, fallback = null, {signal} = {}) {
        return this.#request("fetch", {
            key,
            query: {default: fallback ?? null},
            signal,
        });
    }

    async pop(key, fallback = null, {signal} = {}) {
        return this.#request("pop", {
            key,
            body: {default: fallback ?? null},
            signal,
        });
    }

    async count({signal} = {}) {
        return this.#request("count", {signal});
    }

    async contains(key, {signal} = {}) {
        return this.#request("contains", {key, signal});
    }

    async clear({signal} = {}) {
        await this.#request("clear", {body: {}, signal});
    }

    // The published local-only refusals. These methods never send a request.

    async keys() {
        throw new LocalOnlyError(DICT_LOCAL_ONLY.keys);
    }

    async values() {
        throw new LocalOnlyError(DICT_LOCAL_ONLY.values);
    }

    async items() {
        throw new LocalOnlyError(DICT_LOCAL_ONLY.items);
    }

    async dump() {
        throw new LocalOnlyError(DICT_LOCAL_ONLY.dump);
    }

    async load() {
        throw new LocalOnlyError(DICT_LOCAL_ONLY.load);
    }

    async batched() {
        throw new LocalOnlyError(DICT_LOCAL_ONLY.batched);
    }
}

export class RemoteList {
    #transport;
    #name;

    constructor(transport, name) {
        this.#transport = transport;
        this.#name = name;
    }

    #request(operation, options) {
        return this.#transport.send(LIST_OPERATIONS, "lists", operation, this.#name, options);
    }

    async clear({signal} = {}) {
        await this.#request("clear", {body: {}, signal});
    }

    async contains(value, {signal} = {}) {
        return this.#request("contains", {query: {value}, signal});
    }

    async count({signal} = {}) {
        return this.#request("count", {signal});
    }

    async delete(index, {signal} = {}) {
        await this.#request("delete", {index, signal});
    }

    async deque({signal} = {}) {
        return this.#request("deque", {body: {}, signal});
    }

    async get(index, {signal} = {}) {
        return this.#request("get", {index, signal});
    }

    async insert(index, value, {signal} = {}) {
        await this.#request("insert", {index, body: {value}, signal});
    }

    async pop({signal} = {}) {
        return this.#request("pop", {body: {}, signal});
    }

    async prepend(value, {signal} = {}) {
        await this.#request("prepend", {body: {value}, signal});
    }

    async push(value, {signal} = {}) {
        await this.#request("push", {body: {value}, signal});
    }

    async set(index, value, {signal} = {}) {
        await this.#request("set", {index, body: {value}, signal});
    }

    // The published local-only refusals. These methods never send a request.

    async dump() {
        throw new LocalOnlyError(LIST_LOCAL_ONLY.dump);
    }

    async load() {
        throw new LocalOnlyError(LIST_LOCAL_ONLY.load);
    }

    async batched() {
        throw new LocalOnlyError(LIST_LOCAL_ONLY.batched);
    }
}

export class RemoteQueue {
    #transport;
    #name;

    constructor(transport, name) {
        this.#transport = transport;
        this.#name = name;
    }

    #request(operation, options) {
        return this.#transport.send(QUEUE_OPERATIONS, "queues", operation, this.#name, options);
    }

    async clear({signal} = {}) {
        await this.#request("clear", {body: {}, signal});
    }

    async count({signal} = {}) {
        return this.#request("count", {signal});
    }

    async get(block = true, timeout = null, {signal} = {}) {
        return this.#request("get", {body: {block, timeout}, signal});
    }

    async peek({signal} = {}) {
        return this.#request("peek", {signal});
    }

    async put(data, priority, {signal} = {}) {
        await this.#request("put", {body: {data, priority}, signal});
    }

    // The published local-only refusals. These methods never send a request.

    async dump() {
        throw new LocalOnlyError(QUEUE_LOCAL_ONLY.dump);
    }

    async load() {
        throw new LocalOnlyError(QUEUE_LOCAL_ONLY.load);
    }
}

export class RemoteDatabase {
    #transport;

    constructor(transport) {
        this.#transport = transport;
    }

    dict(name, {secret} = {}) {
        return new RemoteDict(this.#transport, argument(name, "name"), {secret});
    }

    list(name) {
        return new RemoteList(this.#transport, argument(name, "name"));
    }

    queue(name) {
        return new RemoteQueue(this.#transport, argument(name, "name"));
    }
}

export function connect(url, {apiKey, headers, fetch, signal} = {}) {
    return new RemoteDatabase(new Transport(baseUrl(url), {apiKey, headers, fetch, signal}));
}

export {DICT_OPERATIONS, DICT_LOCAL_ONLY, LIST_OPERATIONS, LIST_LOCAL_ONLY, QUEUE_OPERATIONS, QUEUE_LOCAL_ONLY};
