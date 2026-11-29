import {AsyncBeaverDB} from "../web/beaver.js";

const PATH = "/blob-browser.db";

async function write() {
    const db = await new AsyncBeaverDB(PATH).connect();
    try {
        const store = db.blob("files");
        await store.clear();
        await store.put("a", new Uint8Array([0, 255, 1]), {kind: "raw", n: 1});
        await store.set("b", new TextEncoder().encode("text"));
        await Promise.all(
            Array.from({length: 20}, (_, i) =>
                store.put(`c${i}`, new Uint8Array([i]), i === 0 ? {index: i} : undefined)),
        );
        const item = await store.fetch("a");
        const missing = await store.delete("b")
            .then(() => "DELETED")
            .catch(error => error.code);
        const absent = await store.delete("missing").then(() => "DELETED").catch(error => error.code);
        const json = JSON.parse(await store.dump({format: "json", payload: true}));
        const jsonl = await store.dump({format: "jsonl"});
        const copy = db.blob("copy");
        await copy.load(jsonl, {format: "jsonl"});
        return {
            item: [item.key, Array.from(item.data), item.metadata],
            keys: await store.keys(),
            items: (await store.items()).length,
            count: await store.count(),
            contains: [await store.contains("a"), await store.contains("b")],
            missing,
            absent,
            dumped: [json.metadata.count, json.items[0].payload],
            copy: await copy.keys(),
        };
    } finally {
        await db.close();
    }
}

async function read() {
    const db = await new AsyncBeaverDB(PATH).connect();
    try {
        const store = db.blob("files");
        return {
            count: await store.count(),
            a: Array.from(await store.get("a")),
            missing: await store.get("b").then(() => "PRESENT").catch(error => error.code),
        };
    } finally {
        await db.close();
    }
}

self.onmessage = async ({data: {phase}}) => {
    try {
        postMessage({output: phase === "write" ? await write() : await read()});
    } catch (error) {
        postMessage({error: String(error.stack ?? error)});
    }
};
