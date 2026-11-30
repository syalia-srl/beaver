import {AsyncBeaverDB} from "../web/beaver.js";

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
            const scopedSurvives = await outside.get("scoped");

            await db.transaction(async tx => {
                const scoped = tx.use(outside);
                await scoped.set("discarded", [0.75, 0.25]);
                throw new Error("roll back");
            }).catch(() => {});
            const scopedRolledBack = await outside.count();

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
            result.persisted = item;
            result.persistedMetadata = found.hits[0].metadata;
        } finally {
            await reopened.close();
        }
        postMessage(result);
    } catch (error) {
        postMessage({error: String(error.stack ?? error)});
    }
};
