use super::{AsyncMutex, Connection, Database, Duration, Error, Weak, WebResult, error};
use rsqlite_vfs::VfsFilesManager;
use sqlite_wasm_vfs::sahpool::{OpfsSAHPoolCfg, OpfsSAHPoolUtil, install};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::task::ready;

static SQLITE: AsyncMutex<()> = AsyncMutex::new(());
thread_local! {
    static SQL_CURSORS: Cell<usize> = const { Cell::new(0) };
    static OPEN: RefCell<HashMap<String, Weak<AsyncMutex<Connection>>>> = RefCell::default();
}

// Growth makes the VFS busy across OPFS awaits. Gate SQLite polls, releasing
// the lock whenever an operation waits for a transaction to finish.
pub(super) async fn sqlite<T>(operation: impl Future<Output = T>) -> T {
    let mut operation = std::pin::pin!(operation);
    let mut lock = std::pin::pin!(SQLITE.lock());
    poll_fn(|cx| {
        let _guard = ready!(lock.as_mut().poll(cx));
        lock.set(SQLITE.lock());
        operation.as_mut().poll(cx)
    })
    .await
}

fn storage_error(e: sqlite_wasm_vfs::sahpool::OpfsSAHError) -> wasm_bindgen::JsValue {
    error(Error::Worker(e.to_string()))
}

async fn pool() -> WebResult<OpfsSAHPoolUtil> {
    install::<sqlite_wasm_rs::WasmOsCallback>(&OpfsSAHPoolCfg::default(), true)
        .await
        .map_err(storage_error)
}

pub(super) async fn install_opfs() -> WebResult<()> {
    let _guard = SQLITE.lock().await;
    pool().await.map(|_| ())
}

// Reserve an anonymous VFS slot for each live cursor. Only write cursors
// use one, and only if a manager needs SQLite to finish the write VM early.
pub(super) struct CursorSlot;

impl Drop for CursorSlot {
    fn drop(&mut self) {
        SQL_CURSORS.with(|count| count.set(count.get() - 1));
    }
}

pub(super) async fn reserve_cursor_slot() -> WebResult<CursorSlot> {
    let _guard = SQLITE.lock().await;
    // The Node coverage consumer uses the in-memory VFS.
    if js_sys::Reflect::has(&js_sys::global(), &"DedicatedWorkerGlobalScope".into())? {
        let pool = pool().await?;
        let files = pool.names().map_err(storage_error)?;
        let missing_journals = OPEN.with_borrow(|open| {
            open.iter()
                .filter(|(name, connection)| {
                    connection.strong_count() != 0 && !files.contains(&format!("{name}-journal"))
                })
                .count()
        });
        // A scratch file may already be included in the VFS name list.
        pool.ensure_capacity(files.len() + missing_journals + SQL_CURSORS.get() + 1)
            .await
            .map_err(storage_error)?;
    }
    SQL_CURSORS.with(|count| count.set(count.get() + 1));
    Ok(CursorSlot)
}

pub(super) async fn open(path: String, timeout: Duration) -> WebResult<Database> {
    let _guard = SQLITE.lock().await;
    if path == ":memory:" {
        return Database::open_with_timeout(path, timeout)
            .await
            .map_err(error);
    }
    // The VFS uses literal names. SQLite URI aliases and rollback journal
    // names would bypass the one-connection-per-file check.
    if path.is_empty()
        || path.starts_with("file:")
        || path.ends_with("-journal")
        || path.contains('\0')
        || path.len() > 499
    {
        return Err(error(Error::Invalid(
            "expected an ordinary OPFS database path".into(),
        )));
    }
    let active = OPEN.with_borrow_mut(|open| {
        open.retain(|_, connection| connection.strong_count() != 0);
        open.keys().cloned().collect::<Vec<_>>()
    });
    if active.contains(&path) {
        return Err(error(Error::Worker(
            "database is already open in this worker".into(),
        )));
    }
    let pool = pool().await?;
    let files = pool.names().map_err(storage_error)?;
    let missing_db = usize::from(!files.contains(&path));
    // Each open database may hold one rollback journal across awaits. Count
    // cached files from OPFS, including hot journals left by an old worker.
    let missing_journals = active
        .iter()
        .chain(std::iter::once(&path))
        .filter(|name| !files.contains(&format!("{name}-journal")))
        .count();
    pool.ensure_capacity(files.len() + missing_db + missing_journals + SQL_CURSORS.get())
        .await
        .map_err(storage_error)?;
    let db = Database::open_with_timeout(path.clone(), timeout)
        .await
        .map_err(error)?;
    OPEN.with_borrow_mut(|open| open.insert(path, std::sync::Arc::downgrade(&db.connection)));
    Ok(db)
}
