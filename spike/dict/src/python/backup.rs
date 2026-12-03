use super::{error, migrate::MigrationCancel, migrate::MigrationCancelled, sqlite};
use crate::{Error, restore_database_with, work};
use pyo3::prelude::*;

pub(super) fn copy_error(err: Error) -> PyErr {
    match err {
        Error::Cancelled => MigrationCancelled::new_err("copy cancelled before publication"),
        other => error(other),
    }
}

#[pyfunction]
pub(super) fn restore<'py>(
    py: Python<'py>,
    source: String,
    destination: String,
    sealed: bool,
    cancel: &MigrationCancel,
) -> PyResult<Bound<'py, PyAny>> {
    sqlite::require_shared_image(py)?;
    let cancel = cancel.cancellation.clone();
    super::future_into_py(py, async move {
        work(move || restore_database_with(source, destination, sealed, &cancel))
            .await
            .map_err(copy_error)
    })
}
