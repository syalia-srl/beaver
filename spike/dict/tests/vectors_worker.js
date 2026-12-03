import {AsyncBeaverDB} from "../web/beaver.js";

async function calibrationOverlap(db, tinyCount) {
    const name = `calibration-${tinyCount}`;
    const vectors = db.vectors(name, {dim: 2, exactBytes: 1});
    const rows = Array.from({length: tinyCount}, (_, i) =>
        [`a${String(i).padStart(2, "0")}`, [1.1e-5, 0]]);
    rows.push(["z", [1, 1]]);
    for (const [id, values] of rows) await vectors.set(id, values);
    await vectors.createIndex();

    const curve = await vectors.calibrate({k: 1, samples: 4});
    const samples = [];
    for (let i = 0; i < 4; i++) {
        const query = rows[Math.floor(i * rows.length / 4)][1];
        const exact = await vectors.near(query, {k: 1, exact: true});
        const targeted = await vectors.near(query, {k: 1, recall: 0.95});
        const plain = await vectors.near(query, {k: 1});
        samples.push({exactId: exact.hits[0].id, targeted, plain});
    }
    return {curve, samples};
}

self.onmessage = async ({data: {path}}) => {
    try {
        const db = await new AsyncBeaverDB(path).connect();
        let result;
        try {
            const emb = db.vectors("emb", {dim: 2, metric: "euclid", exactBytes: 1024});
            await emb.clear();
            await emb.set("a", [1, 0], {kind: "a"});
            await emb.set("b", [0, 1]);
            await emb.set("c", [0.5, 0.5], {kind: "c"});

            const count = await emb.count();
            const got = await emb.get("a");
            const near = await emb.near([1, 0], {k: 2, exact: true});
            const config = await emb.config();
            const stats = await emb.stats();

            await emb.delete("a");
            const afterDelete = await emb.count();
            let missing;
            try {
                await emb.get("a");
            } catch (error) {
                missing = error.code;
            }

            let blankName;
            let badMetric;
            let badVector;
            try {
                db.vectors("");
            } catch (error) {
                blankName = error.code;
            }
            try {
                db.vectors("bad", {metric: "hamming"});
            } catch (error) {
                badMetric = error.code;
            }
            try {
                await emb.set("broken", [1, "x"]);
            } catch (error) {
                badVector = error.code;
            }

            const stopped = new AbortController();
            stopped.abort();
            let cancelled;
            try {
                await emb.count({signal: stopped.signal});
            } catch (error) {
                cancelled = error.code;
            }

            await db.transaction(async tx => {
                const scoped = tx.vectors("tx-kept", {dim: 2});
                await scoped.set("kept", [1, 1]);
            });
            const committed = await db.vectors("tx-kept", {dim: 2}).count();

            let insideTransaction;
            await db.transaction(async tx => {
                const scoped = tx.vectors("tx-lost", {dim: 2});
                await scoped.set("lost", [2, 2]);
                insideTransaction = await scoped.count();
                throw new Error("roll back");
            }).catch(() => {});
            const rolledBack = await db.vectors("tx-lost", {dim: 2}).count();

            const outside = db.vectors("emb", {dim: 2, metric: "euclid", exactBytes: 1024});
            await db.transaction(async tx => {
                const scoped = tx.use(outside);
                await scoped.set("scoped", [0.25, 0.75]);
            });
            const scopedSurvives = (await outside.get("scoped")).vector;

            await db.transaction(async tx => {
                const scoped = tx.use(outside);
                await scoped.set("discarded", [0.75, 0.25]);
                throw new Error("roll back");
            }).catch(() => {});
            const scopedRolledBack = await outside.count();

            const cosine = db.vectors("cosine-graph", {dim: 2, exactBytes: 1});
            await cosine.set("nearest", [2, 0], {tag: "red"});
            await cosine.set("orthogonal", [0, 3], {tag: "blue"});
            await cosine.set("opposite", [-4, 0], {tag: "blue"});
            await cosine.createIndex();
            const graph = await cosine.near([1, 0], {k: 3});
            const restriction = {
                k: 1,
                candidateIds: ["missing", "nearest", "orthogonal", "opposite", "discarded"],
                filters: [{path: "tag", operator: "==", value: "blue"}],
            };
            const combined = await cosine.near([1, 0], restriction);
            const combinedExact = await cosine.near([1, 0], {...restriction, exact: true});
            const empty = await cosine.near([1, 0], {...restriction, candidateIds: []});
            let pending;
            const rollback = new Error("vector parity rollback");
            try {
                await db.transaction(async tx => {
                    const scoped = tx.use(cosine);
                    await scoped.set("discarded", [1, 0], {tag: "blue"});
                    pending = (await scoped.near([1, 0], restriction)).hits[0].id;
                    throw rollback;
                });
            } catch (error) {
                if (error !== rollback) throw error;
            }
            const afterRollback = await cosine.near([1, 0], restriction);

            const scores = db.vectors("scores", {dim: 2, exactBytes: 1});
            await scores.set("aligned", [2e-5, 0], {tag: "keep"});
            await scores.set("tilted", [1, 1], {tag: "keep"});
            await scores.createIndex();
            const scoreOrders = [];
            for (const query of [1e-5, 1]) {
                for (const k of [1, 2]) {
                    for (const exact of [true, false]) {
                        for (const restricted of [true, false]) {
                            const options = {k, exact};
                            if (restricted) {
                                options.candidateIds = ["tilted", "aligned"];
                                options.filters = [{path: "tag", operator: "==", value: "keep"}];
                            }
                            const search = await scores.near([query, 0], options);
                            scoreOrders.push({query, k, exact, restricted, search});
                        }
                    }
                }
            }
            const zeroErrors = [];
            for (const operation of [
                () => scores.set("zero", [0, 0]),
                () => scores.near([0, 0], {exact: true}),
            ]) {
                try {
                    await operation();
                } catch (error) {
                    zeroErrors.push(error.code);
                }
            }

            const calibration = [
                await calibrationOverlap(db, 80),
                await calibrationOverlap(db, 12),
            ];

            const singleton = db.vectors("singleton", {dim: 2, exactBytes: 1});
            await singleton.set("a", [0, 1]);
            await singleton.createIndex();
            await singleton.set("a", [1, 0], {tag: "replaced"});
            await singleton.set("b", [0, 1]);
            const replaced = await singleton.near([1, 0], {k: 2});
            const replacedExact = await singleton.near([1, 0], {k: 2, exact: true});

            const durable = db.vectors("durable", {dim: 3});
            await durable.set("kept", [1, 2, 3], {note: "kept"});

            await emb.clear();
            const cleared = await emb.count();

            result = {
                count,
                got,
                hitIds: near.hits.map(hit => hit.id),
                firstDistance: near.hits[0].distance,
                firstMetadata: near.hits[0].metadata,
                nearExact: near.stats.exact,
                config,
                stats: {
                    count: stats.count,
                    dim: stats.dim,
                    metric: stats.metric,
                    tier: stats.tier,
                },
                afterDelete,
                missing,
                blankName,
                badMetric,
                badVector,
                cancelled,
                committed,
                insideTransaction,
                rolledBack,
                scopedSurvives,
                scopedRolledBack,
                graphExact: graph.stats.exact,
                combined: combined.hits,
                combinedExact: combinedExact.hits,
                empty: empty.hits,
                pending,
                afterRollback: afterRollback.hits,
                scoreOrders,
                zeroErrors,
                calibration,
                replaced,
                replacedExact,
                cleared,
            };
        } finally {
            await db.close();
        }

        const reopened = await new AsyncBeaverDB(path).connect();
        try {
            const back = reopened.vectors("durable", {dim: 3});
            const item = await back.get("kept");
            const found = await back.near([1, 2, 3], {k: 1});
            const singleton = reopened.vectors("singleton");
            result.replacedReopened = await singleton.near([1, 0], {k: 2});
            result.persisted = item.vector;
            result.persistedMetadata = found.hits[0].metadata;
        } finally {
            await reopened.close();
        }
        postMessage(result);
    } catch (error) {
        postMessage({error: String(error.stack ?? error)});
    }
};
