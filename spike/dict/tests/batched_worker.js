import {AsyncBeaverDB} from "../web/beaver.js";

self.onmessage = async ({data: {path}}) => {
    try {
        const db = await new AsyncBeaverDB(path).connect();
        let result;
        try {
            const files = db.blob("files");
            await files.clear();
            await files.batched(batch => {
                batch.put("a", new Uint8Array([1, 2, 3]), {kind: "a"});
                batch.put("b", new Uint8Array([4, 5]));
            });
            const blobCount = await files.count();
            const blobA = await files.fetch("a");

            const notes = db.docs("notes");
            await notes.clear();
            await notes.batched(batch => {
                batch.index({title: "alpha"}, {id: "a"});
                batch.index({title: "beta"}, {id: "b", fuzzy: true});
            });
            const docCount = await notes.count();
            const docA = await notes.get("a");

            const seen = db.sketch("seen", {capacity: 10_000, membership: 0.01});
            await seen.clear();
            await seen.batched(batch => {
                batch.add("x");
                batch.add("y");
            });
            await seen.flush();
            const seenHits = [
                await seen.contains("x"),
                await seen.contains("y"),
                await seen.contains("z"),
            ];

            const discarded = db.sketch("discarded", {capacity: 10_000, membership: 0.01});
            let stopped;
            try {
                await discarded.batched(batch => {
                    batch.add("never");
                    throw new Error("stop");
                });
            } catch (error) {
                stopped = error.message;
            }
            const discardedHits = await discarded.contains("never");

            result = {
                blobCount,
                blobData: Array.from(blobA.data),
                blobMetadata: blobA.metadata,
                docCount,
                docTitle: docA.body.title,
                seenHits,
                stopped,
                discardedHits,
            };
        } finally {
            await db.close();
        }
        postMessage(result);
    } catch (error) {
        postMessage({error: String(error.stack ?? error)});
    }
};
