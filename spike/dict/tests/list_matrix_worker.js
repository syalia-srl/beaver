import {AsyncBeaverDB} from "../web/beaver.js";

self.onmessage = async ({data: {action,path,format,input}}) => {
    try {
        const db = await new AsyncBeaverDB(path).connect();
        let output = "";
        try {
            const list = db.list("records");
            if (action === "seed") {
                const values = JSON.parse(input);
                await db.transaction(async tx => {
                    const scoped = tx.list("records");
                    await scoped.clear();
                    for (const value of values) await scoped.push(value);
                });
            } else if (action === "load") {
                await list.load(input, {format, strategy: "overwrite"});
            } else if (action === "dump") {
                output = await list.dump({format});
            } else if (action === "read") {
                const values = [];
                for await (const value of list) values.push(value);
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
