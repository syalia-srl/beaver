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

async function checkSearchPreflight(docs, signal) {
    await rejects(docs.search({query: 42, signal}), "INVALID_DATA");
    await rejects(docs.search({query: 42, fuzzy: true, signal}), "INVALID_DATA");
    await rejects(docs.search({query: "alpha", signal}), "CANCELLED");
    for (const [options, message] of [
        [{fuzzy: 1, on: [42]}, "fuzzy must be a boolean"],
        [{on: [42], limit: 1.5, sort: 1}, "search field must be a well-formed string"],
        [{limit: 1.5, offset: 1.5, query: 42}, "limit"],
        [{offset: 1.5, query: 42}, "offset"],
        [{query: 42, where: 1, sort: 1}, "query must be a well-formed string"],
        [{where: 1, sort: 1}, "where must be an array of filters"],
        [{sort: 1}, "sort must be an object of field orders"],
    ]) {
        const submitted = docs.search({...options, signal});
        equal(submitted instanceof Promise, true);
        const error = await submitted.catch(error => error);
        equal([error?.name, error?.code], ["BeaverError", "INVALID_DATA"]);
        equal(error.message.includes(message), true);
    }
}

function ids(rows) {
    return rows.map(row => row.document.id);
}

async function checkQuerySnapshot(docs) {
    await docs.index({n: 1}, {id: "a"});
    await docs.index({n: 2}, {id: "b"});
    const query = docs.query().limit(1);
    const first = query.execute();
    equal(first instanceof Promise, true);
    query.sort({n: "DESC"});
    equal([ids(await first), ids(await query.execute())], [["a"], ["b"]]);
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

        const snapshotDocs = db.docs("snapshot");
        const regressions = await Promise.allSettled([
            checkSearchPreflight(docs, alreadyAborted.signal),
            checkQuerySnapshot(snapshotDocs),
        ]);
        const failures = regressions.flatMap(({reason}) => reason ? [reason.stack] : []);
        if (failures.length) throw Error(failures.join("\n"));

        // Hold the connection while the query waits and abort it from a later
        // worker turn. The lock stays held until the query reports cancellation.
        let entered;
        let release;
        const held = new Promise(resolve => { entered = resolve; });
        const gate = new Promise(resolve => { release = resolve; });
        const transaction = db.transaction(async scope => {
            const scoped = scope.docs("notes");
            equal(await scoped.query().limit(1), output.negative_offset);
            await checkSearchPreflight(scoped, alreadyAborted.signal);
            equal(await scoped.search({query: "alpha", on: new Set(["title"]), limit: 1, offset: 1}),
                output.fts_page);
            entered();
            await gate;
        });
        await Promise.race([held, transaction]);
        const fields = ["title"];
        const filter = {path: "meta.n", operator: ">=", value: 0};
        const waiting = docs.query().fts("alpha", fields).where(filter).limit(1).offset(1);
        let submitted;
        try {
            const scan = snapshotDocs.query().limit(1);
            submitted = Promise.all([waiting.execute(), scan.execute()]);
            scan.sort({n: "DESC"});
            // The life callbacks run before this continuation and reach the held connection.
            await Promise.resolve();
            fields[0] = "absent";
            filter.value = 999;
            waiting.fts("absent", ["title"]).fuzzy("absent").limit(0).offset(0);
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
        const [original, scan] = await submitted;
        equal(original, output.fts_page);
        equal(ids(scan), ["a"]);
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
