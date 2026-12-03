function equal(actual, expected) {
    if (JSON.stringify(actual) !== JSON.stringify(expected)) {
        throw Error(`expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
    }
}

async function rejects(promise, code) {
    const error = await promise.then(() => null, error => error);
    equal([error?.name, error?.code], ["BeaverError", code]);
    return error.code;
}

function build(docs, spec) {
    const query = docs.query();
    if ("fts" in spec) query.fts(spec.fts, spec.on);
    if ("fuzzy" in spec) query.fuzzy(spec.fuzzy);
    for (const [path, operator, value] of spec.filters ?? []) query.where({path, operator, value});
    for (const [field, order] of spec.sort ?? []) query.sort({[field]: order});
    if ("limit" in spec) query.limit(spec.limit);
    if ("offset" in spec) query.offset(spec.offset);
    return query;
}

async function run({entry, phase}) {
    const {AsyncBeaverDB} = await import(entry);
    const fixture = await (await fetch("/document_queries.json")).json();
    const db = await new AsyncBeaverDB("/installed-documents.db").connect();
    try {
        const docs = db.docs("notes");
        if (phase === "write") {
            await docs.batched(batch => {
                for (const [id, body] of Object.entries(fixture.rows)) batch.index(body, {id, fuzzy: true});
            });
        }
        const output = {};
        for (const [name, spec] of Object.entries(fixture.queries)) {
            const query = build(docs, spec);
            output[name] = spec.error
                ? {error: await rejects(query.execute(), spec.error === "fts" ? "INVALID_DATA" : "STORAGE_ERROR")}
                : await query.execute();
        }
        if (phase === "reopen") return output;

        const reusable = docs.query().fts("gamma", ["title"]).fts("alpha", ["title"])
            .fuzzy("al").fuzzy("bet").limit(0).limit(-1).offset(7).offset(-1);
        equal(await reusable, output.intersection);
        equal(await docs.query().sort({"meta.group": "ASC"}).sort({"meta.group": "DESC"})
            .sort({"meta.n": "DESC"}), output.multi_sort);
        const iterated = [];
        for await (const row of reusable) iterated.push(row);
        equal(iterated, output.intersection);
        equal(await docs.search({query: "alpha", on: ["title"], limit: 1, offset: 1}), output.fts_page);
        await rejects(docs.query().where({path: "meta.n", operator: "OR 1=1", value: 1}).execute(), "INVALID_DATA");
        await rejects(docs.query().where({path: "meta.n", operator: "==", value: []}).execute(), "INVALID_DATA");
        await rejects(docs.query().limit(2 ** 53).execute(), "INVALID_DATA");
        await rejects(docs.query().offset(1.5).execute(), "INVALID_DATA");
        const alreadyAborted = new AbortController();
        alreadyAborted.abort();
        await rejects(reusable.execute({signal: alreadyAborted.signal}), "CANCELLED");

        // Hold the connection while the query waits and abort it from a later
        // worker turn. The lock stays held until the query reports cancellation.
        let entered;
        let release;
        const held = new Promise(resolve => { entered = resolve; });
        const gate = new Promise(resolve => { release = resolve; });
        const transaction = db.transaction(async scope => {
            equal(await scope.docs("notes").query().limit(1), output.negative_offset);
            entered();
            await gate;
        });
        await held;
        try {
            const abort = new AbortController();
            const pending = reusable.execute({signal: abort.signal});
            const stop = ({data}) => { if (data === "abort query") abort.abort(); };
            self.addEventListener("message", stop);
            try {
                postMessage({waiting: true});
                await rejects(pending, "CANCELLED");
            } finally {
                self.removeEventListener("message", stop);
            }
        } finally {
            release();
            await transaction;
        }
        equal(await reusable.execute(), output.intersection);
        const stale = docs.query();
        await db.close();
        await rejects(stale.execute(), "SESSION_CLOSED");
        return output;
    } finally {
        await db.close();
    }
}

self.onmessage = async ({data}) => {
    if (data === "abort query") return;
    try {
        postMessage({output: await run(data)});
    } catch (error) {
        postMessage({error: String(error.stack ?? error)});
    }
};
