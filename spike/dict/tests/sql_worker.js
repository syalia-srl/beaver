import {AsyncBeaverDB} from "../web/beaver.js";

function equal(actual, expected) {
    if (JSON.stringify(actual) !== JSON.stringify(expected)) {
        throw new Error(`expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
    }
}

self.onmessage = async ({data}) => {
    const db = await new AsyncBeaverDB("sql-contract.db").connect();
    try {
        const conn = db.connection;
        if (data === "restart") {
            equal(await db.dict("managed").get("before-recovery"), true);
            equal(await (await conn.execute("SELECT id FROM quota WHERE id=999")).fetchall(), [[999]]);
            const cursor = await conn.execute("INSERT INTO quota VALUES (1000) RETURNING id");
            await db.dict("managed").set("after-recovery", true);
            equal(await cursor.fetchall(), [[1000]]);
            await db.close();
            self.postMessage({passed: true});
            return;
        }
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
        // Keep both write statements live while the manager starts.
        const retained = await conn.execute("INSERT INTO app VALUES (132, NULL) RETURNING id");
        const unreadAutocommit = await conn.execute("INSERT INTO app VALUES (133, NULL) RETURNING id");
        await db.dict("managed").set("autocommit", true);
        equal(await retained.fetchone(), [132]);
        equal(retained.rowcount, 1);
        equal(await retained.fetchone(), null);
        await unreadAutocommit.close();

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
        async function rejects(operation, code, label) {
            try { await operation(); }
            catch (error) {
                if (error.code === code) return;
                throw new Error(label + ": " + error.stack);
            }
            throw new Error(label + ": expected " + code);
        }

        // A bad second row fails after the drain has already written a row.
        const bad = await conn.execute(`
            INSERT INTO app VALUES (200, NULL), (201, NULL)
            RETURNING CASE id WHEN 200 THEN 'ok' ELSE CAST(X'FF' AS TEXT) END`);
        await rejects(() => db.dict("managed").set("failed", true), "INVALID_DATA", "drain");
        await rejects(() => bad.fetchone(), "INVALID_DATA", "terminal drain failure");
        await rejects(() => bad.fetchone(), "INVALID_DATA", "repeated fetch");
        await rejects(() => bad.close(), "INVALID_DATA", "close preserves cause");
        equal(await db.dict("managed").contains("failed"), false);
        equal(await (await conn.execute("SELECT id FROM app WHERE id BETWEEN 200 AND 201 ORDER BY id")).fetchall(),
            [[200], [201]]);

        await conn.execute("INSERT INTO app VALUES (202, NULL) RETURNING id");
        await db.dict("managed").set("discarded-wrapper", true);
        await db.close();
        await db.connect();
        const quotaConn = db.connection;

        // Exactly 64 MiB after the 9-byte encoding overhead on each BLOB.
        await quotaConn.executescript("CREATE TABLE quota(id INTEGER)");
        const full = await quotaConn.execute(`
            WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<64)
            INSERT INTO quota SELECT i FROM n RETURNING zeroblob(1048567)`);
        await db.dict("managed").set("exact-quota", true);
        const overflow = await quotaConn.execute("INSERT INTO quota VALUES (65) RETURNING NULL");
        await rejects(() => db.dict("managed").set("over-quota", true), "SQL_SPOOL_LIMIT", "byte limit");
        await rejects(() => overflow.close(), "SQL_SPOOL_LIMIT", "typed close");
        await full.close();

        const live = [];
        for (let i = 0; i < 16; i++) {
            live.push(await quotaConn.execute("INSERT INTO quota VALUES (0) RETURNING id"));
            await db.dict("managed").set("slot", i);
        }
        const readers = [];
        for (let i = 0; i < 20; i++) readers.push(await quotaConn.execute("SELECT 1"));
        const extra = await quotaConn.execute("INSERT INTO quota VALUES (0) RETURNING id");
        await rejects(() => db.dict("managed").set("over-slots", true), "SQL_SPOOL_LIMIT", "slot limit");
        await rejects(() => extra.close(), "SQL_SPOOL_LIMIT", "slot error retained");
        await live.pop().close();

        const abortSpool = await quotaConn.execute(`
            WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<500)
            INSERT INTO quota SELECT i FROM n RETURNING id`);
        await db.dict("managed").set("reused-slot", true);
        const controller = new AbortController();
        // Queue the abort at the first inter-batch yield.
        const fetching = abortSpool.fetchall({signal: controller.signal});
        setTimeout(() => controller.abort(), 0);
        await rejects(() => fetching, "CANCELLED", "abort spooled fetch");
        await rejects(() => abortSpool.fetchone(), "SESSION_CLOSED", "retained aborted cursor");
        const replacement = await quotaConn.execute("INSERT INTO quota VALUES (0) RETURNING id");
        await db.dict("managed").set("after-abort", true);
        equal(await replacement.fetchone(), [0]);
        await db.close();
        await db.connect();
        equal(await (await db.connection.execute("SELECT count(*) FROM quota WHERE id=65")).fetchone(), [2]);

        const recovery = await db.connection.execute("INSERT INTO quota VALUES (999) RETURNING id");
        await db.dict("managed").set("before-recovery", true);
        const prototype = FileSystemSyncAccessHandle.prototype;
        const flush = prototype.flush;
        prototype.flush = () => { throw new DOMException("synthetic close failure", "QuotaExceededError"); };
        try {
            await rejects(() => recovery.close(), "SQL_SPOOL_RECOVERY_REQUIRED", "xClose");
        } finally {
            prototype.flush = flush;
        }
        await rejects(() => db.close(), "SQL_SPOOL_RECOVERY_REQUIRED", "database close recovery");
        await rejects(() => db.connect(), "SQL_SPOOL_RECOVERY_REQUIRED", "reopen needs a new worker");
        self.postMessage({passed: true});
    } catch (error) {
        self.postMessage({error: error.stack || String(error)});
    } finally {
        await db.close();
    }
};
