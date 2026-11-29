"""Test-only offline transfer of SQLite bytes from closed OPFS workers."""


async def transfer_sqlite(page, replacement=None, path="/file-exchange.db"):
    # Test-only access to sqlite-wasm-vfs's .opaque slots after worker shutdown.
    return await page.evaluate(
        """async ([replacement, path]) => {
        const root = await navigator.storage.getDirectory();
        const pool = await root.getDirectoryHandle(".opfs-sahpool");
        const slots = await pool.getDirectoryHandle(".opaque");
        for await (const slot of slots.values()) {
            const bytes = new Uint8Array(await (await slot.getFile()).arrayBuffer());
            const end = bytes.indexOf(0);
            const name = new TextDecoder().decode(bytes.subarray(0, end));
            if (name !== path) continue;
            if (replacement) {
                const output = await slot.createWritable();
                await output.write(bytes.subarray(0, 4096));
                await output.write(Uint8Array.from(replacement));
                await output.close();
                return null;
            }
            return [...bytes.subarray(4096)];
        }
        throw Error("SQLite file slot missing");
    }""",
        [replacement, path],
    )
