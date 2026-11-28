use super::*;
use pyo3::{
    exceptions::{PyKeyError, PyRuntimeError, PyValueError},
    prelude::*,
};
use pyo3_async_runtimes::tokio::future_into_py;

fn error(e: Error) -> PyErr {
    match e {
        Error::Missing(k) => PyKeyError::new_err(k),
        Error::Invalid(s) => PyValueError::new_err(s),
        other => PyRuntimeError::new_err(other.to_string()),
    }
}
#[pyclass]
struct Db(Database);
#[pyfunction]
fn open_db(py: Python<'_>, path: String) -> PyResult<Bound<'_, PyAny>> {
    future_into_py(py, async move {
        Database::open(path).await.map(Db).map_err(error)
    })
}
#[pymethods]
impl Db {
    fn session<'a>(&self, py: Python<'a>, write: Option<bool>) -> PyResult<Bound<'a, PyAny>> {
        let db = self.0.clone();
        future_into_py(
            py,
            async move { db.session(write).await.map(Tx).map_err(error) },
        )
    }
}
#[pyclass]
struct Tx(Session);
#[pymethods]
impl Tx {
    fn call<'a>(
        &self,
        py: Python<'a>,
        op: String,
        name: String,
        key: String,
        value: String,
        ttl: Option<f64>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let tx = self.0.clone();
        future_into_py(py, async move {
            let value =
                serde_json::from_str(&value).map_err(|e| PyValueError::new_err(e.to_string()))?;
            tx.call(op, name, key, value, ttl)
                .await
                .map(|v| v.to_string())
                .map_err(error)
        })
    }
    fn finish<'a>(&self, py: Python<'a>, commit: bool) -> PyResult<Bound<'a, PyAny>> {
        let tx = self.0.clone();
        future_into_py(py, async move { tx.finish(commit).await.map_err(error) })
    }
}
#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(open_db, m)?)
}
