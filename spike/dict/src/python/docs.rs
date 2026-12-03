use super::{error, future_into_py, load_strategy};
use crate::{DocQuery, Docs, Filter, Operator, Order};
use pyo3::prelude::*;
use serde_json::Value;

#[pyclass]
pub(super) struct PyDocs(pub Docs);

#[pymethods]
impl PyDocs {
    fn index_raw<'py>(
        &self,
        py: Python<'py>,
        id: String,
        body: String,
        fts: bool,
        fuzzy: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let docs = self.0.clone();
        future_into_py(py, async move {
            docs.index_raw(id, body, fts, fuzzy).await.map_err(error)
        })
    }

    fn index_many_raw<'py>(
        &self,
        py: Python<'py>,
        items: Vec<(String, String, bool, bool)>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let docs = self.0.clone();
        future_into_py(py, async move {
            docs.index_many_raw(items).await.map_err(error)
        })
    }

    fn get_raw<'py>(&self, py: Python<'py>, id: String) -> PyResult<Bound<'py, PyAny>> {
        let docs = self.0.clone();
        future_into_py(py, async move {
            docs.get_raw(&id)
                .await
                .map(|doc| (doc.id, doc.body))
                .map_err(error)
        })
    }

    fn get_many_raw<'py>(&self, py: Python<'py>, ids: Vec<String>) -> PyResult<Bound<'py, PyAny>> {
        let docs = self.0.clone();
        future_into_py(py, async move {
            docs.get_many_raw(ids)
                .await
                .map(|docs| {
                    docs.into_iter()
                        .map(|doc| (doc.id, doc.body))
                        .collect::<Vec<_>>()
                })
                .map_err(error)
        })
    }

    #[pyo3(signature = (id, target=None))]
    fn drop<'py>(
        &self,
        py: Python<'py>,
        id: String,
        target: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let docs = self.0.clone();
        future_into_py(py, async move {
            let target = target.unwrap_or_else(|| id.clone());
            docs.drop_with_target(&id, &target).await.map_err(error)
        })
    }

    #[pyo3(signature = (filters, fts=None, on=Vec::new(), fuzzy=None, sort=String::new(), limit=None, offset=None))]
    fn search_raw<'py>(
        &self,
        py: Python<'py>,
        filters: String,
        fts: Option<String>,
        on: Vec<String>,
        fuzzy: Option<String>,
        sort: String,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let docs = self.0.clone();
        let filters = parse_filters(&filters)?;
        let sort = parse_sort(&sort)?;
        future_into_py(py, async move {
            docs.query_raw(DocQuery {
                fts,
                on,
                fuzzy,
                filters,
                sort,
                limit,
                offset,
            })
            .await
            .map(|rows| {
                rows.into_iter()
                    .map(|row| (row.id, row.body, row.score))
                    .collect::<Vec<_>>()
            })
            .map_err(error)
        })
    }

    fn count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let docs = self.0.clone();
        future_into_py(py, async move { docs.count().await.map_err(error) })
    }

    fn clear<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let docs = self.0.clone();
        future_into_py(py, async move { docs.clear().await.map_err(error) })
    }

    fn snapshot_raw<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let docs = self.0.clone();
        future_into_py(py, async move {
            docs.snapshot_raw()
                .await
                .map(|docs| {
                    docs.into_iter()
                        .map(|doc| (doc.id, doc.body))
                        .collect::<Vec<_>>()
                })
                .map_err(error)
        })
    }

    fn load_raw<'py>(
        &self,
        py: Python<'py>,
        strategy: &str,
        items: Vec<(String, String)>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let docs = self.0.clone();
        let strategy = load_strategy(strategy)?;
        future_into_py(py, async move {
            docs.load_raw(strategy, items).await.map_err(error)
        })
    }
}

#[derive(serde::Deserialize)]
struct FilterSpec {
    path: String,
    operator: String,
    value: Value,
}

pub(super) fn parse_filters(filters: &str) -> PyResult<Vec<Filter>> {
    let specs = serde_json::from_str::<Vec<FilterSpec>>(filters)
        .map_err(|error| super::error(crate::Error::Json(error)))?;
    specs
        .into_iter()
        .map(|spec| {
            Ok(Filter {
                path: spec.path,
                operator: Operator::parse(&spec.operator).map_err(error)?,
                value: spec.value,
            })
        })
        .collect()
}

fn parse_sort(sort: &str) -> PyResult<Vec<(String, Order)>> {
    let pairs = serde_json::from_str::<Vec<(String, String)>>(sort)
        .map_err(|error| super::error(crate::Error::Json(error)))?;
    pairs
        .into_iter()
        .map(|(field, order)| Ok((field, Order::parse(&order).map_err(error)?)))
        .collect()
}
