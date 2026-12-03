import {AsyncBeaverDB} from "../web/beaver.js";

function equal(actual, expected) {
    if (JSON.stringify(actual) !== JSON.stringify(expected)) {
        throw new Error(`expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
    }
}

self.onmessage = async () => {
    const db = await new AsyncBeaverDB("sql-contract.db").connect();
    try {
        const conn = db.connection;
        await conn.executescript("CREATE TABLE app(id INTEGER PRIMARY KEY, payload BLOB)");
        const inserted = await conn.execute("INSERT INTO app VALUES (:id, :payload) RETURNING id",
            {id: 9007199254740993n, payload: new Uint8Array([0, 255])});
        equal(inserted.rowcount, -1);
        if ((await inserted.fetchone())[0] !== 9007199254740993n) throw new Error("lost bigint");
        equal(inserted.rowcount, 1);
        await inserted.close();
        const cursor = await conn.execute("SELECT payload FROM app");
        equal([...(await cursor.fetchone())[0]], [0, 255]);
        await cursor.close();

        const stream = await conn.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < 1000000000) SELECT i FROM n");
        equal(await stream.fetchone(), [1]);
        equal((await stream.fetchmany(100)).length, 100);
        const abort = new AbortController();
        const reading = stream.fetchall({signal: abort.signal});
        setTimeout(() => abort.abort(), 10);
        try {
            await reading;
            throw new Error("expected cancellation");
        } catch (error) {
            equal(error.code, "CANCELLED");
        }
        await stream.close();

        let phase = "begin";
        try {
            await db.transaction(async scope => {
                phase = "manager write";
                await scope.dict("managed").set("key", "value");
                phase = "raw write";
                await scope.connection.execute("INSERT INTO app VALUES (1, NULL) RETURNING id");
                throw new Error("roll back");
            });
        } catch (error) {
            if (error.message !== "roll back") throw new Error(phase + ": " + error.stack);
        }
        equal(await db.dict("managed").contains("key"), false);
        const count = await conn.execute("SELECT count(*) FROM app");
        equal(await count.fetchone(), [1]);
        await count.close();
        try {
            await conn.execute("PRAGMA optimize");
            throw new Error("expected authorizer rejection");
        } catch (error) {
            equal(error.code, "SQL_DENIED");
        }
        self.postMessage({passed: true});
    } catch (error) {
        self.postMessage({error: error.stack || String(error)});
    } finally {
        await db.close();
    }
};
