import { webcrypto } from "node:crypto";
import { readFileSync } from "node:fs";
import { parentPort, Worker, workerData } from "node:worker_threads";
import { pathToFileURL } from "node:url";

if (parentPort === null) {
    const worker = new Worker(new URL(import.meta.url), { workerData: process.argv.slice(2) });
    worker.once("message", (snapshot) => process.stdout.write(JSON.stringify([snapshot])));
} else {
    globalThis.crypto ??= webcrypto;
    const [gluePath, wasmPath, layoutPath] = workerData;
    // Import the web glue as ESM even in a directory without package.json.
    const glue = await import(pathToFileURL(gluePath));
    const exports = await glue.default({ module_or_path: readFileSync(wasmPath) });
    await glue.exercise_list();
    await glue.exercise_queue();
    await glue.exercise_log();
    await glue.exercise_lock();
    await glue.exercise_channel();
    await glue.exercise_readonly();
    const memory = new DataView(exports.memory.buffer);
    const layout = JSON.parse(readFileSync(layoutPath, "utf8"));
    const snapshot = layout.map(([, , address, length]) =>
        Array.from({ length }, (_, index) =>
            memory.getBigUint64(address + index * 8, true).toString()
        )
    );
    parentPort.postMessage(snapshot);
}
