use super::{error, future_into_py, load_strategy};
use crate::Blob;
use pyo3::prelude::*;

#[pyclass]
pub(super) struct PyBlob(pub Blob);

#[pymethods]
impl PyBlob {
    fn put_raw<'py>(
        &self,
        py: Python<'py>,
        key: String,
        data: Vec<u8>,
        metadata: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let blob = self.0.clone();
        future_into_py(py, async move {
            blob.put_raw(key, data, metadata).await.map_err(error)
        })
    }

    fn get<'py>(&self, py: Python<'py>, key: String) -> PyResult<Bound<'py, PyAny>> {
        let blob = self.0.clone();
        future_into_py(py, async move { blob.get(&key).await.map_err(error) })
    }

    fn fetch_raw<'py>(&self, py: Python<'py>, key: String) -> PyResult<Bound<'py, PyAny>> {
        let blob = self.0.clone();
        future_into_py(py, async move {
            blob.fetch_raw(&key)
                .await
                .map(|item| (item.key, item.data, item.metadata))
                .map_err(error)
        })
    }

    fn set_raw<'py>(
        &self,
        py: Python<'py>,
        key: String,
        data: Vec<u8>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let blob = self.0.clone();
        future_into_py(
            py,
            async move { blob.set_raw(key, data).await.map_err(error) },
        )
    }

    fn delete<'py>(&self, py: Python<'py>, key: String) -> PyResult<Bound<'py, PyAny>> {
        let blob = self.0.clone();
        future_into_py(py, async move { blob.delete(&key).await.map_err(error) })
    }

    fn count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let blob = self.0.clone();
        future_into_py(py, async move { blob.count().await.map_err(error) })
    }

    fn contains<'py>(&self, py: Python<'py>, key: String) -> PyResult<Bound<'py, PyAny>> {
        let blob = self.0.clone();
        future_into_py(py, async move { blob.contains(&key).await.map_err(error) })
    }

    fn clear<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let blob = self.0.clone();
        future_into_py(py, async move { blob.clear().await.map_err(error) })
    }

    fn keys<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let blob = self.0.clone();
        future_into_py(py, async move { blob.keys().await.map_err(error) })
    }

    fn items<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let blob = self.0.clone();
        future_into_py(py, async move { blob.items().await.map_err(error) })
    }

    fn snapshot_raw<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let blob = self.0.clone();
        future_into_py(py, async move { blob.snapshot_raw().await.map_err(error) })
    }

    fn load_raw<'py>(
        &self,
        py: Python<'py>,
        strategy: &str,
        items: Vec<(String, Vec<u8>, Option<String>)>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let blob = self.0.clone();
        let strategy = load_strategy(strategy)?;
        future_into_py(py, async move {
            blob.load_raw(strategy, items).await.map_err(error)
        })
    }

    fn write_batch_raw<'py>(
        &self,
        py: Python<'py>,
        items: Vec<(String, Vec<u8>, Option<String>)>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let blob = self.0.clone();
        future_into_py(py, async move {
            blob.write_batch_raw(items).await.map_err(error)
        })
    }
}
