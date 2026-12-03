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
        await db.transaction(async scope => {
            const returning = await scope.connection.execute(`
                WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<130)
                INSERT INTO app SELECT i, NULL FROM n RETURNING id`);
            equal(await returning.fetchone(), [1]);
            await scope.transaction(async nested => {
                await nested.dict("managed").set("during", true);
            });
            equal(returning.rowcount, -1);
            equal(await returning.fetchall(), Array.from({length: 129}, (_, i) => [i + 2]));
            equal(returning.rowcount, 130);
            const unread = await scope.connection.execute(`
                INSERT INTO app VALUES (131, X'00FF')
                RETURNING payload, id, NULL, 1.5, 'text'`);
            await scope.dict("managed").set("before-close", true);
            const [payload, ...rest] = await unread.fetchone();
            equal([...payload], [0, 255]);
            equal(rest, [131, null, 1.5, "text"]);
            await unread.close();
        });
        equal(await db.dict("managed").get("during"), true);
        equal(await db.dict("managed").get("before-close"), true);
        // Keep the first wrapper alive and discard the second. Progress must
        // work whether or not the browser has run garbage collection yet.
        const retained = await conn.execute("INSERT INTO app VALUES (132, NULL) RETURNING id");
        await conn.execute("INSERT INTO app VALUES (133, NULL) RETURNING id");
        await db.dict("managed").set("autocommit", true);
        equal(await retained.fetchone(), [132]);
        equal(retained.rowcount, 1);
        equal(await retained.fetchone(), null);

        const inputError = new Error("parameter source failed");
        function* parameters(id) {
            yield [id];
            throw inputError;
        }
        try {
            await conn.executemany("INSERT INTO app VALUES (?, NULL)", parameters(134));
            throw new Error("expected parameter error");
        } catch (error) {
            if (error !== inputError) throw error;
        }
        try {
            await db.transaction(scope => scope.connection.executemany(
                "INSERT INTO app VALUES (?, NULL)", parameters(135)));
            throw new Error("expected parameter error");
        } catch (error) {
            if (error !== inputError) throw error;
        }
        const committed = await conn.execute("SELECT id FROM app WHERE id BETWEEN 131 AND 135 ORDER BY id");
        equal(await committed.fetchall(), [[131], [132], [133], [134]]);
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
