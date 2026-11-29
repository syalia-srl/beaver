import {AsyncBeaverDB} from "../web/beaver.js";

self.onmessage = async ({data: {path}}) => {
    try {
        const db = await new AsyncBeaverDB(path).connect();
        try {
            const log = db.log("audit", {indexed: ["actor", "duration"]});
            await log.clear();
            await log.log({actor: "reader", duration: 900}, 1000);
            await log.batched(async batch => {
                batch.log({actor: "reader", duration: 2000}, 1000.5);
                batch.log({actor: "writer", duration: 50}, 1000.5);
            });
            const count = await log.count();
            const rebuilt = await log.reindex();
            const indexes = await log.indexes();
            const plan = await log.explain([{path: "actor", operator: "==", value: "reader"}]);
            const rows = await log.range({
                where: [{path: "duration", operator: ">", value: 100}],
                order: "DESC",
            });
            const envelope = JSON.parse(await log.dump({format: "json"}));
            const copy = db.log("copy");
            await copy.load(await log.dump({format: "jsonl"}), {format: "jsonl"});
            const copied = await copy.range();

            // The live cursor fixes its boundary on the first next(); an entry
            // appended afterwards must arrive through the same iterator.
            const live = log.live({pollIntervalMs: 20});
            const pending = live.next();
            await new Promise(resolve => setTimeout(resolve, 150));
            await log.log({actor: "live", duration: 1});
            const step = await pending;
            await live.return();

            postMessage({count, rebuilt, indexes, plan, rows, envelope, copied, next: step.value});
        } finally {
            await db.close();
        }
    } catch (error) {
        postMessage({error: String(error.stack ?? error)});
    }
};
