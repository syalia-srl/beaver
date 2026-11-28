import {AsyncBeaverDB} from "../web/beaver.js";

function equal(actual, expected) {
    if (JSON.stringify(actual) !== JSON.stringify(expected)) {
        throw Error(`expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
    }
}

self.onmessage = async ({data}) => {
    try {
        const db = await new AsyncBeaverDB("/contract.db").connect();
        const d = db.dict("contract");
        if (data === "interrupt") {
            await db.transaction(async tx => {
                await tx.dict("contract").set("saved", "uncommitted");
                postMessage({ok:true});
                // The harness terminates the worker before commit.
                await new Promise(()=>{});
            });
        } else if (data === "reopen") {
            equal(await d.get("saved"), 17);
            equal(await db.dict("other").contains("discarded"), false);
        } else {
            const cases = await (await fetch("./cases.json")).json();
            for (const [op,args,expected] of cases) equal((await d[op](...args)) ?? null, expected);
            await db.transaction(async tx => { await tx.dict("contract").set("saved",17); });
            const bulk=db.dict("bulk");
            await bulk.batched(batch=>batch.set("a",1));
            try {
                await bulk.batched(batch=>{batch.set("b",2); batch.set("c",3,-1);});
                throw Error("invalid batch accepted");
            } catch (e) { equal(e.message.includes("ttl_seconds"),true); }
            equal(await bulk.count(),1);
            let concurrent;
            try {
                await db.transaction(async tx => {
                    await tx.dict("contract").delete("saved");
                    await tx.dict("other").set("discarded",true);
                    concurrent = d.get("saved");
                    throw Error("abort");
                });
            } catch (e) { equal(e.message, "abort"); }
            equal(await concurrent,17);
            let missing = false;
            try { await d.get("absent"); } catch (e) { missing = e.message.includes("missing key"); }
            equal(missing,true);
            await d.set("ttl",1,0.01);
            await new Promise(resolve=>setTimeout(resolve,50));
            equal(await d.fetch("ttl","expired"),"expired");
            const items = [];
            for await (const pair of d.items()) items.push(pair);
            equal(items,[["saved",17]]);
        }
        await db.close();
        postMessage({ok:true});
    } catch (error) { postMessage({ok:false,error:String(error.stack ?? error)}); }
};
