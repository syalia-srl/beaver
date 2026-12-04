// Integration test for the packed beaver-db/remote dictionary subpath.
//
// It packs spike/dict/web, installs the tarball into a clean temporary project,
// imports the public subpath through Node's package resolver and drives the
// eleven list and five queue operations, plus the eight dictionary operations,
// against a real beaver 3.0 Python server.
//
// Run with: BEAVER_PYTHON=/path/to/venv/bin/python node spike/dict/tests/js_remote_dict.mjs

import assert from "node:assert/strict";
import {spawn, spawnSync} from "node:child_process";
import {createServer} from "node:net";
import {mkdtemp, mkdir, rm, writeFile} from "node:fs/promises";
import {createRequire} from "node:module";
import {tmpdir} from "node:os";
import {dirname, join} from "node:path";
import {pathToFileURL} from "node:url";
import {fileURLToPath} from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const web = join(here, "..", "web");
const python = process.env.BEAVER_PYTHON;

const SERVER_SCRIPT = `
import asyncio
import sys

import uvicorn
from beaver.core import AsyncBeaverDB
from beaver.server import create_app

db, port, key = sys.argv[1], int(sys.argv[2]), sys.argv[3]


async def main():
    database = AsyncBeaverDB(db)
    await database.connect()
    return database


application = create_app(asyncio.run(main()), api_key=key or None)
uvicorn.run(application, host="127.0.0.1", port=port, log_level="error")
`;

function freePort() {
    return new Promise((resolve, reject) => {
        const server = createServer();
        server.on("error", reject);
        server.listen(0, "127.0.0.1", () => {
            const {port} = server.address();
            server.close(error => error ? reject(error) : resolve(port));
        });
    });
}

function waitForExit(child) {
    return new Promise(resolve => {
        if (child.exitCode !== null || child.signalCode !== null) {
            resolve();
            return;
        }
        child.once("exit", resolve);
    });
}

async function waitForServer(base, apiKey) {
    for (let attempt = 0; attempt < 200; attempt += 1) {
        try {
            const response = await fetch(`${base}/dicts/probe/count`, {
                headers: {Authorization: `Bearer ${apiKey}`},
            });
            if (response.status < 500) return;
        } catch {
            // The server has not bound the port yet.
        }
        await new Promise(resolve => setTimeout(resolve, 100));
    }
    throw new Error("beaver server did not start within 20 seconds");
}

async function installedRemote() {
    const root = await mkdtemp(join(tmpdir(), "beaver-js-remote-"));
    const dist = join(root, "dist");
    const consumer = join(root, "consumer");
    await mkdir(dist);
    await mkdir(consumer);
    await writeFile(join(consumer, "package.json"), JSON.stringify({
        name: "beaver-js-remote-consumer",
        private: true,
        type: "module",
    }));

    const packed = spawnSync("npm", [
        "pack",
        "--ignore-scripts",
        "--json",
        "--pack-destination",
        dist,
        web,
    ], {encoding: "utf8"});
    assert.equal(packed.status, 0, packed.stderr);
    const [{filename}] = JSON.parse(packed.stdout);
    const tarball = join(dist, filename);

    const installed = spawnSync("npm", [
        "install",
        "--ignore-scripts",
        "--no-audit",
        "--no-fund",
        tarball,
    ], {cwd: consumer, encoding: "utf8"});
    assert.equal(installed.status, 0, installed.stderr);

    const require = createRequire(join(consumer, "entry.cjs"));
    const resolved = require.resolve("beaver-db/remote");
    assert.ok(resolved.endsWith("remote.js"), `unexpected remote entry: ${resolved}`);
    return {root, module: await import(pathToFileURL(resolved).href)};
}

async function exercise(remote, base, apiKey) {
    const {
        AuthenticationError,
        BeaverRemoteError,
        KeyNotFoundError,
        LIST_LOCAL_ONLY,
        LocalOnlyError,
        QUEUE_LOCAL_ONLY,
        RemoteTimeoutError,
        RemoteValueError,
        connect,
    } = remote;

    assert.equal(Object.keys(remote.LIST_OPERATIONS).length, 11);
    assert.equal(Object.keys(remote.QUEUE_OPERATIONS).length, 5);

    const db = connect(base, {apiKey});
    const records = db.dict("records");

    assert.equal(await records.count(), 0);
    assert.equal(await records.contains("missing"), false);

    const key = "a b!*'()";
    const value = {n: 1, text: "slash", nested: [true, null]};
    await records.set(key, value);
    assert.equal(await records.contains(key), true);
    assert.deepEqual(await records.get(key), value);
    assert.equal(await records.count(), 1);

    assert.deepEqual(await records.fetch("absent", {fallback: 1}), {fallback: 1});
    assert.deepEqual(await records.fetch("absent"), null);

    await records.set("popped", "value", 30);
    assert.equal(await records.pop("popped"), "value");
    assert.equal(await records.contains("popped"), false);

    assert.equal(await records.pop("absent", "fallback"), "fallback");
    await records.delete(key);
    assert.equal(await records.count(), 0);

    await records.set("cleared", true);
    await records.clear();
    assert.equal(await records.count(), 0);

    // Eleven list operations: ordering, negative and out-of-range indexes.
    const sequence = db.list("sequence");
    assert.equal(await sequence.count(), 0);
    assert.equal(await sequence.pop(), null);
    assert.equal(await sequence.deque(), null);

    assert.equal(await sequence.push(2), undefined);
    await sequence.push(3);
    assert.equal(await sequence.prepend(1), undefined);
    assert.equal(await sequence.insert(1, 9), undefined);
    assert.deepEqual(
        [await sequence.get(0), await sequence.get(1), await sequence.get(2), await sequence.get(3)],
        [1, 9, 2, 3],
    );
    assert.equal(await sequence.get(-1), 3);
    assert.equal(await sequence.contains(9), true);
    assert.equal(await sequence.contains(8), false);
    assert.equal(await sequence.count(), 4);

    assert.equal(await sequence.set(0, 7), undefined);
    assert.equal(await sequence.get(0), 7);
    assert.equal(await sequence.pop(), 3);
    assert.equal(await sequence.deque(), 7);
    assert.equal(await sequence.delete(0), undefined);
    assert.equal(await sequence.count(), 1);
    assert.equal(await sequence.get(0), 2);

    // The native engine raises IndexError for any index outside the list; the
    // wire carries it as a 500 envelope with the class name.
    await assert.rejects(
        () => sequence.get(1),
        error => error instanceof BeaverRemoteError &&
            error.code === "IndexError" && error.status === 500,
    );
    await assert.rejects(
        () => sequence.get(-2),
        error => error instanceof BeaverRemoteError && error.code === "IndexError",
    );

    await sequence.clear();
    assert.equal(await sequence.count(), 0);

    // Five queue operations: priority ordering, the default blocking get, an
    // explicit non-blocking get and a timeout that expires.
    const jobs = db.queue("jobs");
    await jobs.clear();
    assert.equal(await jobs.count(), 0);
    assert.equal(await jobs.peek(), null);

    await jobs.put({n: "second"}, 1);
    await jobs.put({n: "first"}, 1);
    await jobs.put({n: "high"}, 2);
    const peeked = await jobs.peek();
    assert.deepEqual(peeked.data, {n: "second"});
    assert.equal(peeked.priority, 1);
    assert.ok(Number.isFinite(peeked.timestamp) && peeked.timestamp > 0);
    assert.equal(await jobs.count(), 3);

    const first = await jobs.get();
    assert.deepEqual(first.data, {n: "second"});
    assert.equal(first.priority, 1);
    const second = await jobs.get(false);
    assert.deepEqual(second.data, {n: "first"});
    assert.ok(second.timestamp >= first.timestamp);
    const third = await jobs.get(true, null);
    assert.deepEqual(third.data, {n: "high"});
    assert.equal(third.priority, 2);

    await assert.rejects(
        () => jobs.get(false),
        error => error instanceof BeaverRemoteError && error.code === "IndexError",
    );
    await assert.rejects(
        () => jobs.get(true, 0.05),
        error => error instanceof RemoteTimeoutError &&
            error.code === "TimeoutError" && error.status === 409,
    );
    assert.equal(await jobs.count(), 0);
    await jobs.clear();

    await assert.rejects(
        () => records.get("absent"),
        error => error instanceof KeyNotFoundError &&
            error.code === "KeyError" && error.status === 404,
    );

    const unauthenticated = connect(base, {apiKey: `${apiKey}-wrong`});
    await assert.rejects(
        () => unauthenticated.dict("records").count(),
        error => error instanceof AuthenticationError &&
            error.code === "AuthError" && error.status === 401,
    );

    const vault = db.dict("vault", {secret: "s3cret"});
    await vault.set("token", "abc");
    assert.equal(await vault.get("token"), "abc");
    await assert.rejects(
        () => db.dict("vault").get("token"),
        error => error instanceof RemoteValueError &&
            error instanceof BeaverRemoteError && error.status === 400,
    );

    let requests = 0;
    const observed = connect(base, {
        apiKey,
        fetch: (...args) => {
            requests += 1;
            return fetch(...args);
        },
    });
    await assert.rejects(
        () => observed.dict("records").keys(),
        error => error instanceof LocalOnlyError &&
            error.message.includes("no streaming on the wire yet"),
    );
    const observedList = observed.list("sequence");
    const observedQueue = observed.queue("jobs");
    for (const [method, message] of [
        ["dump", LIST_LOCAL_ONLY.dump],
        ["load", LIST_LOCAL_ONLY.load],
        ["batched", LIST_LOCAL_ONLY.batched],
    ]) {
        await assert.rejects(
            () => observedList[method](),
            error => error instanceof LocalOnlyError && error.message === message,
        );
    }
    for (const [method, message] of [
        ["dump", QUEUE_LOCAL_ONLY.dump],
        ["load", QUEUE_LOCAL_ONLY.load],
    ]) {
        await assert.rejects(
            () => observedQueue[method](),
            error => error instanceof LocalOnlyError && error.message === message,
        );
    }
    assert.equal(requests, 0);

    const aborted = new AbortController();
    aborted.abort();
    await assert.rejects(
        () => records.count({signal: aborted.signal}),
        error => error.name === "AbortError",
    );
    await assert.rejects(
        () => sequence.count({signal: aborted.signal}),
        error => error.name === "AbortError",
    );
    await assert.rejects(
        () => jobs.count({signal: aborted.signal}),
        error => error.name === "AbortError",
    );
    assert.equal(await records.count({signal: new AbortController().signal}), 0);
}

async function main() {
    if (!python) {
        throw new Error("set BEAVER_PYTHON to a Python with beaver 3.0 installed");
    }

    const {root, module} = await installedRemote();
    const port = await freePort();
    const base = `http://127.0.0.1:${port}`;
    const apiKey = "integration-key";
    const dbPath = join(root, "server.db");
    const server = spawn(python, ["-c", SERVER_SCRIPT, dbPath, String(port), apiKey], {
        cwd: root,
        stdio: ["ignore", "ignore", "pipe"],
    });
    let stderr = "";
    server.stderr.setEncoding("utf8");
    server.stderr.on("data", chunk => { stderr += chunk; });

    try {
        await waitForServer(base, apiKey);
        await exercise(module, base, apiKey);
        console.log("ok 11 list + 5 queue operations, 8 dictionary operations, typed errors, local-only refusals, abort");
    } finally {
        server.kill("SIGTERM");
        await waitForExit(server);
        await rm(root, {recursive: true, force: true});
        if (server.exitCode && server.exitCode !== 0) {
            console.error(stderr);
        }
    }
}

main().catch(error => {
    console.error(error);
    process.exitCode = 1;
});
