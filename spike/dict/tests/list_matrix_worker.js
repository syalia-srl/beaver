import {AsyncBeaverDB} from "../web/beaver.js";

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
                        else await scoped.push(value);
                    }
                });
            } else if (action === "load") {
                await collection.load(input, {format, strategy: "overwrite"});
            } else if (action === "dump") {
                output = await collection.dump({format});
            } else if (action === "read") {
                const values = [];
                const records = modality === "log" ? await collection.range() : collection;
                for await (const value of records) values.push(value);
                output = JSON.stringify(values);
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
