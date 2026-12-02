use super::error as py_error;
use crate::Error;
use pyo3::create_exception;
use pyo3::prelude::*;

create_exception!(
    _native,
    MigrationCancelled,
    pyo3::exceptions::PyRuntimeError
);

/// A cooperative cancellation token for a native migration.
///
/// Python calls `cancel()` from the event-loop thread when its awaiting task is
/// cancelled; the native copy checks the flag at every batch and immediately
/// before publishing. If the publish has already won, the native call returns
/// the completed report instead of a cancellation error.
#[pyclass]
pub(super) struct MigrationCancel {
    cancellation: crate::MigrateCancellation,
}

#[pymethods]
impl MigrationCancel {
    #[new]
    fn new() -> Self {
        Self {
            cancellation: crate::MigrateCancellation::new(),
        }
    }

    fn cancel(&self) {
        self.cancellation.cancel();
    }

    #[getter]
    fn cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }
}

/// Inspect a beaver 1.x archive and return the report as JSON.
///
/// The GIL is released for the whole native read so a caller's event loop keeps
/// running while a large archive is counted.
#[pyfunction]
#[pyo3(signature = (source, immutable=false))]
pub(super) fn plan_legacy_migration(
    py: Python<'_>,
    source: String,
    immutable: bool,
) -> PyResult<String> {
    let report = py
        .detach(move || crate::plan_migration_with(source, immutable))
        .map_err(py_error)?;
    serde_json::to_string(&report)
        .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
}

/// Write a 2.5 copy of a beaver 1.x archive and return the report as JSON.
///
/// The GIL is released while the native copy runs. `cancel` is checked at each
/// batch boundary and immediately before the no-clobber publish.
#[pyfunction]
#[pyo3(signature = (source, destination, immutable=false, cancel=None))]
pub(super) fn migrate_legacy_database(
    py: Python<'_>,
    source: String,
    destination: String,
    immutable: bool,
    cancel: Option<&MigrationCancel>,
) -> PyResult<String> {
    let cancellation = cancel
        .map(|token| token.cancellation.clone())
        .unwrap_or_default();
    let result = py.detach(move || {
        crate::migrate_database_with(source, destination, immutable, &cancellation)
    });
    match result {
        Ok(report) => serde_json::to_string(&report)
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string())),
        Err(Error::Cancelled) => Err(MigrationCancelled::new_err(
            "migration canceled before the destination was published",
        )),
        Err(error) => Err(py_error(error)),
    }
}
