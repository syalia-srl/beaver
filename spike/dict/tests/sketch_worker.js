import {AsyncBeaverDB} from "../web/beaver.js";

self.onmessage = async ({data: {path}}) => {
    try {
        const db = await new AsyncBeaverDB(path).connect();
        let result;
        try {
            const seen = db.sketch("seen", {capacity: 10_000, membership: 0.01, count: 0.01});
            await seen.clear();
            await seen.add("a");
            await seen.addMany(["b", "c"]);
            const contains = [await seen.contains("a"), await seen.contains("z")];
            const many = await seen.containsMany(["a", "b", "z"], {cached: true});
            const pending = await seen.stats();
            await seen.flush();
            const after = await seen.stats();
            const count = await seen.count();

            const left = db.sketch("left", {capacity: 10_000, membership: 0.01});
            const right = db.sketch("right", {capacity: 10_000, membership: 0.01});
            await left.add("left-item");
            await right.add("right-item");
            await left.merge(right);
            const merged = [await left.contains("left-item"), await left.contains("right-item")];

            const models = db.sketch("models", {capacity: 1_000, membership: 0.01, encoding: "json"});
            await models.add({b: 1, a: 2});
            const canonical = await models.contains({a: 2, b: 1});
            const modelsStats = await models.stats();

            const senders = db.sketch("senders", {count: 0.01});
            await senders.addMany(["ana", "ben", "ana"]);
            const sendersStats = await senders.stats();
            let noFilter;
            try {
                await senders.contains("ana");
            } catch (error) {
                noFilter = error.code;
            }

            let rawObject;
            try {
                await left.add({a: 1});
            } catch (error) {
                rawObject = error.code;
            }

            await seen.clear();
            const cleared = [await seen.contains("a"), await seen.count()];

            const changed = db.sketch("models", {capacity: 2_000, membership: 0.01, encoding: "json"});
            let mismatch;
            try {
                await changed.contains({a: 2});
            } catch (error) {
                mismatch = error.code;
            }

            await db.transaction(async tx => {
                const scoped = tx.sketch("tx-kept", {capacity: 10_000, membership: 0.01});
                await scoped.add("kept");
                await scoped.flush();
            });
            const committed = await db.sketch("tx-kept", {capacity: 10_000, membership: 0.01}).contains("kept");

            let insideTransaction;
            await db.transaction(async tx => {
                const scoped = tx.sketch("tx-lost", {capacity: 10_000, membership: 0.01});
                await scoped.add("lost");
                await scoped.flush();
                insideTransaction = await scoped.contains("lost");
                throw new Error("roll back");
            }).catch(() => {});
            const rolledBack = await db.sketch("tx-lost", {capacity: 10_000, membership: 0.01}).contains("lost");

            const legacy = db.sketch("legacy", {capacity: 1_000, errorRate: 0.02});
            await legacy.add("old");
            const legacyStats = await legacy.stats();
            let bothDials;
            try {
                db.sketch("both", {membership: 0.01, errorRate: 0.02});
            } catch (error) {
                bothDials = error.code;
            }

            let blankName;
            let badEncoding;
            try {
                db.sketch("");
            } catch (error) {
                blankName = error.code;
            }
            try {
                db.sketch("bad", {encoding: "protobuf"});
            } catch (error) {
                badEncoding = error.code;
            }
            const stopped = new AbortController();
            stopped.abort();
            let cancelled;
            try {
                await seen.count({signal: stopped.signal});
            } catch (error) {
                cancelled = error.code;
            }

            const reused = db.sketch("reused", {capacity: 1_000, membership: 0.01});
            await db.transaction(async tx => {
                await tx.use(reused).add("via-scope");
            });
            const scopeUsed = await reused.contains("via-scope");

            const durable = db.sketch("durable", {capacity: 1_000, membership: 0.01});
            await durable.add("kept");
            const bytes = await durable.toBytes();

            result = {
                contains,
                many,
                pending: {pending: pending.pending, exists: pending.exists},
                after: {
                    pending: after.pending,
                    exists: after.exists,
                    revision: after.revision,
                    bytes: after.bytes,
                    estimate: after.hll.estimate,
                },
                count,
                merged,
                canonical,
                modelsEncoding: modelsStats.encoding,
                senders: {bits: sendersStats.bloom.bits, p: sendersStats.hll.p},
                noFilter,
                rawObject,
                cleared,
                mismatch,
                committed,
                insideTransaction,
                rolledBack,
                legacy: {
                    membership: legacyStats.bloom.membership_error,
                    count: legacyStats.hll.error,
                },
                bothDials,
                blankName,
                badEncoding,
                cancelled,
                scopeUsed,
                bytes: bytes.length,
            };
        } finally {
            await db.close();
        }

        const reopened = await new AsyncBeaverDB(path).connect();
        try {
            const back = reopened.sketch("durable", {capacity: 1_000, membership: 0.01});
            result.persisted = await back.contains("kept");
        } finally {
            await reopened.close();
        }
        postMessage(result);
    } catch (error) {
        postMessage({error: String(error.stack ?? error)});
    }
};
