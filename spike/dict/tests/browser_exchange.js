import {AsyncBeaverDB} from "../web/beaver.js";

self.onmessage = async ({data}) => {
    const db = await new AsyncBeaverDB("/interop.db").connect();
    try {
        const records = db.dict("interop");
        await records.load(data.dump, {format: data.format});
        const record = await records.get("from-python");
        if (record["$serde_json::private::Number"] !== "42" ||
            record.text !== "café" || record.n !== Number.MAX_SAFE_INTEGER) {
            throw Error("Python document changed during import");
        }
        await db.transaction(async tx => {
            await tx.dict("interop").set("from-browser", [record, null, false]);
        });
        const dump = await records.dump({format: data.format});
        self.postMessage({dump});
    } catch (error) {
        self.postMessage({error: String(error)});
    } finally {
        await db.close();
    }
};
