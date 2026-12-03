import {AsyncBeaverDB} from "../web/beaver.js";

const PATH = "/docs-browser.db";

async function write() {
    const db = await new AsyncBeaverDB(PATH).connect();
    try {
        const docs = db.docs("notes");
        await docs.clear();
        const first = await docs.index(
            {title: "alpha beta", meta: {n: 1}},
            {fuzzy: true},
        );
        await docs.index({title: "beta gamma", meta: {n: 2}}, {id: "b"});
        await Promise.all(Array.from({length: 20}, (_, i) =>
            docs.index({title: `alpha ${i}`, meta: {n: i + 3}}, {id: `c${i}`, fuzzy: true})));
        const fetched = await docs.get(first.id);
        const many = await docs.getMany(["b", "missing", first.id]);
        const hits = await docs.search({query: "alpha"});
        const fuzzy = await docs.search({query: "alphi", fuzzy: true});
        const filtered = await docs.search({
            where: [{path: "meta.n", operator: ">=", value: 21}],
            sort: {"meta.n": "DESC"},
            limit: 2,
        });
        const pageIds = async options => (await docs.search({
            where: [{path: "meta.n", operator: ">=", value: 21}],
            sort: {"meta.n": "DESC"},
            ...options,
        })).map(hit => hit.document.id);
        const pages = await Promise.all([
            pageIds({limit: -1}),
            pageIds({limit: -8, offset: 1}),
            pageIds({offset: 1}),
            pageIds({limit: 1, offset: -1}),
            pageIds({limit: 0}),
            pageIds({limit: -1, offset: 10}),
            pageIds({query: "alpha", where: [{path: "meta.n", operator: ">=", value: 22}], limit: -1}),
        ]);
        const boundaryPages = await Promise.all([
            pageIds({limit: Number.MIN_SAFE_INTEGER, offset: Number.MIN_SAFE_INTEGER}),
            pageIds({limit: Number.MAX_SAFE_INTEGER}),
            pageIds({limit: -1, offset: Number.MAX_SAFE_INTEGER}),
        ]);
        let rejectedPages = 0;
        for (const field of ["limit", "offset"]) {
            const message = `${field} must be an integer between ${Number.MIN_SAFE_INTEGER} and ${Number.MAX_SAFE_INTEGER}`;
            for (const value of [2 ** 53, -(2 ** 53), 2 ** 64, -(2 ** 64), 1.5, NaN, Infinity, -Infinity]) {
                const error = await pageIds({limit: 1, [field]: value}).then(
                    () => null, error => error,
                );
                if (error?.code !== "INVALID_DATA" || error.message !== message) {
                    throw Error(`${field}=${value}: expected INVALID_DATA (${message}), got ${error?.code}: ${error?.message}`);
                }
                rejectedPages++;
            }
        }
        const reusedPage = await pageIds({limit: 1, offset: 1});
        const missing = await docs.drop("missing").then(() => "DROPPED").catch(error => error.code);
        await docs.drop("b");
        const json = JSON.parse(await docs.dump({format: "json"}));
        const jsonl = await docs.dump({format: "jsonl"});
        const copy = db.docs("copy");
        await copy.load(jsonl, {format: "jsonl"});
        return {
            id: first.id,
            fetched: fetched.body,
            many: many.map(doc => doc.id),
            count: await docs.count(),
            hits: hits.map(hit => hit.document.id).sort(),
            fuzzy: fuzzy.map(hit => hit.document.id).sort(),
            scores: fuzzy.every(hit => hit.score > 0),
            filtered: filtered.map(hit => hit.document.id),
            pages,
            boundaryPages,
            rejectedPages,
            reusedPage,
            missing,
            envelope: json.metadata,
            copy: await copy.count(),
            copyHit: (await copy.search({query: "alpha"})).length,
        };
    } finally {
        await db.close();
    }
}

async function read() {
    const db = await new AsyncBeaverDB(PATH).connect();
    try {
        const docs = db.docs("notes");
        return {
            count: await docs.count(),
            hits: (await docs.search({query: "alpha"})).length,
            missing: await docs.get("b").then(() => "PRESENT").catch(error => error.code),
            ids: (await docs.snapshot()).map(doc => doc.id).length,
        };
    } finally {
        await db.close();
    }
}

self.onmessage = async ({data: {phase}}) => {
    try {
        const output = phase === "write" ? await write() : await read();
        postMessage({output});
    } catch (error) {
        postMessage({error: String(error.stack ?? error)});
    }
};
