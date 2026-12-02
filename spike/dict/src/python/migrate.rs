use super::error;
use pyo3::prelude::*;

/// Inspect a beaver 1.x archive and return the report as JSON.
#[pyfunction]
pub(super) fn plan_legacy_migration(source: String) -> PyResult<String> {
    let report = crate::plan_migration(source).map_err(error)?;
    serde_json::to_string(&report).map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
}

/// Write a 2.5 copy of a beaver 1.x archive and return the report as JSON.
#[pyfunction]
pub(super) fn migrate_legacy_database(source: String, destination: String) -> PyResult<String> {
    let report = crate::migrate_database(source, destination).map_err(error)?;
    serde_json::to_string(&report).map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
}
