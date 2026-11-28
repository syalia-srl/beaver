use pyo3::{exceptions::PyRuntimeError, prelude::*, sync::PyOnceLock, types::PyDict};
use rusqlite::Connection;

static SHARED_IMAGE: PyOnceLock<bool> = PyOnceLock::new();

pub(super) fn require_shared_image(py: Python<'_>) -> PyResult<()> {
    if *SHARED_IMAGE.get_or_init(py, || probe(py).is_some()) {
        Ok(())
    } else {
        Err(PyRuntimeError::new_err(concat!(
            "Beaver cannot open a file-backed database: ",
            "Python sqlite3 and Beaver must share one SQLite library with shared-cache support. ",
            "Use system CPython with Beaver built against the same system libsqlite3, or use :memory:.",
        )))
    }
}

// A named in-memory database with cache=shared is visible only through the
// same SQLite instance. Open it from both clients and check that Python can
// read Beaver's schema while the native connection is alive.
fn probe(py: Python<'_>) -> Option<()> {
    let mut nonce = [0; 16];
    getrandom::getrandom(&mut nonce).ok()?;
    let uri = format!(
        "file:beaver-link-{:032x}?mode=memory&cache=shared",
        u128::from_ne_bytes(nonce)
    );
    let native = Connection::open(&uri).ok()?;
    native
        .execute_batch("CREATE TABLE beaver_link_probe (id INTEGER)")
        .ok()?;

    let keywords = PyDict::new(py);
    keywords.set_item("uri", true).ok()?;
    let python = py
        .import("_sqlite3")
        .ok()?
        .getattr("connect")
        .ok()?
        .call((&uri,), Some(&keywords))
        .ok()?;
    let query = python.call_method1("execute", ("SELECT id FROM beaver_link_probe",));
    python.call_method0("close").ok()?;
    query.ok()?;
    Some(())
}
