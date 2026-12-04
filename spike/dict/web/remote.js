// Async HTTP client for a running beaver 3.0 server.
//
// This entry point imports no WASM, OPFS or worker code: it works in a modern
// browser and in Node with the platform's `fetch`. The operation table mirrors
// `beaver.api.DICT_OPERATIONS`; every request travels through one transport.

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

const DICT_LOCAL_ONLY = Object.freeze({
    keys: "dict.keys() is only available on local databases (no streaming on the wire yet)",
    values: "dict.values() is only available on local databases",
    items: "dict.items() is only available on local databases",
    dump: "dict.dump() is only available on local databases (no chunked transfer yet)",
    load: "dict.load() is only available on local databases (no chunked transfer yet)",
    batched: "dict.batched() is only available on local databases (transactional session cannot cross HTTP)",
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

export class RemoteDatabase {
    #transport;

    constructor(transport) {
        this.#transport = transport;
    }

    dict(name, {secret} = {}) {
        return new RemoteDict(this.#transport, argument(name, "name"), {secret});
    }
}

export function connect(url, {apiKey, headers, fetch, signal} = {}) {
    return new RemoteDatabase(new Transport(baseUrl(url), {apiKey, headers, fetch, signal}));
}

export {DICT_OPERATIONS, DICT_LOCAL_ONLY};
