import {AsyncBeaverDB} from "../web/beaver.js";

function bytes(text) {
    const raw = atob(text);
    const out = new Uint8Array(raw.length);
    for (let i = 0; i < raw.length; i++) out[i] = raw.charCodeAt(i);
    return out;
}

function base64(data) {
    let text = "";
    for (const byte of data) text += String.fromCharCode(byte);
    return btoa(text);
}

self.onmessage = async ({data: {action,path,format,input,modality = "list"}}) => {
    try {
        const db = await new AsyncBeaverDB(path).connect();
        let output = "";
        try {
            const collection = db[modality]("records");
            if (action === "seed") {
                const values = JSON.parse(input);
                await db.transaction(async tx => {
                    const scoped = tx[modality]("records");
                    await scoped.clear();
                    for (const value of values) {
                        if (modality === "queue") await scoped.put(value.data, value.priority);
                        else if (modality === "log") await scoped.log(value.data, value.timestamp);
                        else if (modality === "blob") {
                            await scoped.put(value.key, bytes(value.data), value.metadata);
                        } else if (modality === "docs") {
                            await scoped.index(value.body, {
                                id: value.id, fts: value.fts, fuzzy: value.fuzzy,
                            });
                        } else await scoped.push(value);
                    }
                });
            } else if (action === "load") {
                await collection.load(input, {format, strategy: "overwrite"});
            } else if (action === "dump") {
                output = await collection.dump({format, payload: modality === "blob"});
            } else if (action === "read") {
                if (modality === "docs") {
                    const fts = await collection.search({query: "alpha"});
                    const fuzzy = await collection.search({query: "alphi", fuzzy: true});
                    output = JSON.stringify({
                        documents: (await collection.snapshot())
                            .map(doc => ({id: doc.id, body: doc.body})),
                        fts: fts.map(hit => [hit.document.id, hit.score]),
                        fuzzy: fuzzy.map(hit => [hit.document.id, hit.score]),
                    });
                } else if (modality === "blob") {
                    const records = [];
                    for (const key of await collection.keys()) {
                        const item = await collection.fetch(key);
                        records.push({
                            key: item.key,
                            metadata: item.metadata,
                            data: base64(item.data),
                        });
                    }
                    output = JSON.stringify(records);
                } else {
                    const values = [];
                    const records = modality === "log" ? await collection.range() : collection;
                    for await (const value of records) values.push(value);
                    output = JSON.stringify(values);
                }
            } else {
                throw Error("unknown operation");
            }
        } finally {
            await db.close();
        }
        postMessage({output});
    } catch (error) {
        postMessage({error: String(error.stack ?? error)});
    }
};
