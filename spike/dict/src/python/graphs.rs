use super::{error, future_into_py};
use crate::Graph;
use pyo3::prelude::*;

#[pyclass]
pub(super) struct PyGraph(pub Graph);

#[pymethods]
impl PyGraph {
    #[pyo3(signature = (source, target, label, metadata=None))]
    fn link<'py>(
        &self,
        py: Python<'py>,
        source: String,
        target: String,
        label: String,
        metadata: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let graph = self.0.clone();
        future_into_py(py, async move {
            graph
                .link(source, target, label, metadata)
                .await
                .map_err(error)
        })
    }

    fn unlink<'py>(
        &self,
        py: Python<'py>,
        source: String,
        target: String,
        label: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let graph = self.0.clone();
        future_into_py(py, async move {
            graph.unlink(&source, &target, &label).await.map_err(error)
        })
    }

    fn linked<'py>(
        &self,
        py: Python<'py>,
        source: String,
        target: String,
        label: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let graph = self.0.clone();
        future_into_py(py, async move {
            graph.linked(&source, &target, &label).await.map_err(error)
        })
    }

    fn get<'py>(
        &self,
        py: Python<'py>,
        source: String,
        target: String,
        label: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let graph = self.0.clone();
        future_into_py(py, async move {
            graph
                .get(&source, &target, &label)
                .await
                .map(|edge| (edge.source, edge.target, edge.label, edge.metadata))
                .map_err(error)
        })
    }

    #[pyo3(signature = (source, label=None))]
    fn children<'py>(
        &self,
        py: Python<'py>,
        source: String,
        label: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let graph = self.0.clone();
        future_into_py(py, async move {
            graph
                .children(&source, label.as_deref())
                .await
                .map_err(error)
        })
    }

    #[pyo3(signature = (target, label=None))]
    fn parents<'py>(
        &self,
        py: Python<'py>,
        target: String,
        label: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let graph = self.0.clone();
        future_into_py(py, async move {
            graph
                .parents(&target, label.as_deref())
                .await
                .map_err(error)
        })
    }

    #[pyo3(signature = (source, label=None))]
    fn edges<'py>(
        &self,
        py: Python<'py>,
        source: String,
        label: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let graph = self.0.clone();
        future_into_py(py, async move {
            graph
                .edges(&source, label.as_deref())
                .await
                .map(|edges| {
                    edges
                        .into_iter()
                        .map(|edge| (edge.target, edge.label, edge.metadata))
                        .collect::<Vec<_>>()
                })
                .map_err(error)
        })
    }

    fn count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let graph = self.0.clone();
        future_into_py(py, async move { graph.count().await.map_err(error) })
    }

    fn clear<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let graph = self.0.clone();
        future_into_py(py, async move { graph.clear().await.map_err(error) })
    }
}
