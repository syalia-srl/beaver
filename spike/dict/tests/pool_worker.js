import {AsyncBeaverDB} from "../web/beaver.js";
import init, {install_opfs} from "../web/pkg/beaver_dict.js";

const names = Array.from({length: 18}, (_, i) => `/pool-${i}.db`);
const open = path => new AsyncBeaverDB(path).connect();
let checks = 0;

function check(condition, message) {
    if (!condition) throw Error(message);
    checks++;
}

async function rejects(operation, code, message) {
    const error = await operation().then(() => undefined, error => error);
    check(error?.code === code && message.test(error.message), String(error));
}

async function seed(path, value) {
    const db = await open(path);
    await db.transaction(async tx => {
        await tx.dict("mixed").set("index", value);
        await tx.list("mixed").push(value);
        await tx.queue("mixed").put({index: value}, value);
    });
    await db.close();
}

async function verify(path, value) {
    const db = await open(path);
    check(await db.dict("mixed").get("index") === value, `dictionary ${path}`);
    check(await db.list("mixed").get(0) === value, `list ${path}`);
    const head = await db.queue("mixed").peek();
    check(head?.data.index === value && head.priority === value, `queue ${path}`);
    check(await db.queue("mixed").count() === 1, `queue count ${path}`);
    await db.close();
}

async function exercise() {
    for (const [i, path] of names.slice(0, 5).entries()) await seed(path, i);
    const db = await open(names[0]);
    await rejects(() => open(names[0]), "STORAGE_ERROR", /already open/);
    for (const path of ["file:/pool-0.db", "", "/pool-0.db-journal", "x\0y", "x".repeat(500)]) {
        await rejects(() => open(path), "INVALID_DATA", /ordinary OPFS/);
    }
    await db.close();
    // Two opens of the same file race while creating a slot. One owns it.
    const results = await Promise.allSettled([open(names[5]), open(names[5])]);
    check(results[0].status === "fulfilled", "first open succeeds");
    check(results[1].reason?.code === "STORAGE_ERROR", "second open is rejected");
    await results[0].value.close();
    await seed(names[5], 5);

    const writer = await open(names[0]);
    const other = await open(names[1]);
    const directory = FileSystemDirectoryHandle.prototype;
    const getFileHandle = directory.getFileHandle;
    const gate = Promise.withResolvers();
    const growing = Promise.withResolvers();
    directory.getFileHandle = async function (...args) {
        if (args[1]?.create && this.name === ".opaque") {
            growing.resolve();
            await gate.promise;
        }
        return getFileHandle.apply(this, args);
    };
    let waiting;
    try {
        await writer.transaction(async tx => {
            await tx.dict("mixed").set("during-growth", true);
            // This waits for the writer's lease. Growth must still proceed.
            waiting = writer.list("mixed").push(100);
            const opening = seed(names[6], 6);
            await growing.promise;
            const modifying = other.transaction(async scope => {
                await scope.list("mixed").push(101);
                await scope.dict("mixed").set("during-growth", true);
            });
            const scoped = tx.transaction(async scope => scope.list("mixed").push(102));
            try {
                const paused = await Promise.race([
                    Promise.all([modifying, scoped]).then(() => false),
                    new Promise(resolve => setTimeout(resolve, 20, true)),
                ]);
                check(paused, "SQLite calls wait while OPFS growth is suspended");
            } finally {
                gate.resolve();
            }
            await Promise.all([opening, modifying, scoped]);
        });
        await waiting;
        check(await writer.list("mixed").get(-1) === 100, "queued write completed");
        check(await other.list("mixed").get(-1) === 101, "other connection wrote during open");
        check(await writer.list("mixed").get(1) === 102, "nested scope wrote during open");
    } finally {
        directory.getFileHandle = getFileHandle;
        gate.resolve();
        await Promise.all([writer.close(), other.close()]);
    }
    for (let i = 7; i < names.length; i++) await seed(names[i], i);
}

self.onmessage = async ({data: phase}) => {
    try {
        if (phase === "create") {
            await exercise();
        } else if (phase === "reopen") {
            for (const [i, path] of names.entries()) await verify(path, i);
            await seed("/after-reopen.db", 18);
            await verify("/after-reopen.db", 18);
        } else if (phase === "quota") {
            await rejects(() => open("/quota.db"), "STORAGE_ERROR", /quota|space/i);
            const db = await open(names[0]);
            check(await db.dict("mixed").get("index") === 0, "prior data survives quota failure");
            await db.close();
        } else if (phase === "retry") {
            await seed("/quota.db", 19);
            await verify("/quota.db", 19);
        } else if (phase === "metadata-failure") {
            const db = await open(names[0]);
            const handle = FileSystemSyncAccessHandle.prototype;
            const write = handle.write;
            let failures = 0;
            // Fail journal slot association and its cleanup. No database page
            // is changed since these writes target the VFS header at offset 0.
            handle.write = function (buffer, options) {
                if (options?.at === 0) {
                    failures++;
                    throw new DOMException("Injected OPFS header write failure", "UnknownError");
                }
                return write.call(this, buffer, options);
            };
            try {
                await rejects(() => db.dict("mixed").set("failed-write", 1), "STORAGE_ERROR", /./);
            } finally {
                handle.write = write;
                await db.close();
            }
            check(failures >= 2, "namespace write and cleanup both failed");
            await rejects(() => open(names[1]), "STORAGE_ERROR", /recover/i);
        } else if (phase === "recovery") {
            await verify(names[0], 0);
            const db = await open(names[0]);
            check(await db.dict("mixed").fetch("failed-write", null) === null, "failed write rolled back");
            await db.close();
        } else if (phase === "install") {
            const [first, second] = await Promise.all([open(":memory:"), open(":memory:")]);
            await first.list("memory").push(1);
            check(await second.list("memory").count() === 0, "independent in-memory databases");
            await Promise.all([first.close(), second.close()]);
            await init();
            await install_opfs();
        }
        self.postMessage({checks});
    } catch (error) {
        self.postMessage({error: error.stack});
    }
};
