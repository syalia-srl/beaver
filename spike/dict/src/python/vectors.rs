use super::{error, future_into_py};
use crate::{Metric, Near, Vectors};
use pyo3::prelude::*;

#[pyclass]
pub(super) struct PyVectors(pub Vectors);

#[pymethods]
impl PyVectors {
    fn set<'py>(
        &self,
        py: Python<'py>,
        id: String,
        vector: Vec<f32>,
        metadata: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let collection = self.0.clone();
        future_into_py(py, async move {
            collection
                .set_with(&id, vector, metadata)
                .await
                .map_err(error)
        })
    }

    fn set_bytes<'py>(
        &self,
        py: Python<'py>,
        id: String,
        bytes: Vec<u8>,
        metadata: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let collection = self.0.clone();
        future_into_py(py, async move {
            collection
                .set_bytes(&id, bytes, metadata)
                .await
                .map_err(error)
        })
    }

    fn get<'py>(&self, py: Python<'py>, id: String) -> PyResult<Bound<'py, PyAny>> {
        let collection = self.0.clone();
        future_into_py(py, async move {
            let item = collection.fetch(&id).await.map_err(error)?;
            Ok((item.id, item.vector, item.metadata, item.score))
        })
    }

    fn delete<'py>(&self, py: Python<'py>, id: String) -> PyResult<Bound<'py, PyAny>> {
        let collection = self.0.clone();
        future_into_py(
            py,
            async move { collection.delete(&id).await.map_err(error) },
        )
    }

    fn count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let collection = self.0.clone();
        future_into_py(py, async move { collection.count().await.map_err(error) })
    }

    fn clear<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let collection = self.0.clone();
        future_into_py(py, async move { collection.clear().await.map_err(error) })
    }

    #[pyo3(signature = (query, k=10, recall=None, exact=false, candidate_ids=None, filters="[]"))]
    fn near<'py>(
        &self,
        py: Python<'py>,
        query: Vec<f32>,
        k: usize,
        recall: Option<f32>,
        exact: bool,
        candidate_ids: Option<Vec<String>>,
        filters: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let filters = super::docs::parse_filters(filters)?;
        let collection = self.0.clone();
        future_into_py(py, async move {
            let mut options = if exact {
                Near::exact(k)
            } else if let Some(recall) = recall {
                Near::recall(k, recall)
            } else {
                Near::k(k)
            };
            options.candidate_ids = candidate_ids;
            options.filters = filters;
            let found = collection.near(query, options).await.map_err(error)?;
            let hits = found
                .hits
                .into_iter()
                .map(|hit| (hit.id, hit.distance, hit.metadata, hit.vector, hit.score))
                .collect::<Vec<_>>();
            Ok((hits, stats_dict(&found.stats)))
        })
    }

    #[pyo3(signature = (k=10, samples=32))]
    fn calibrate<'py>(
        &self,
        py: Python<'py>,
        k: usize,
        samples: usize,
    ) -> PyResult<Bound<'py, PyAny>> {
        let collection = self.0.clone();
        future_into_py(py, async move {
            let curve = collection.calibrate(k, samples).await.map_err(error)?;
            let points = curve
                .points
                .into_iter()
                .map(|point| {
                    (
                        point.ef,
                        point.recall,
                        point.sd,
                        point.p95_us,
                        point.samples,
                    )
                })
                .collect::<Vec<_>>();
            Ok((curve.k, curve.samples, points, curve.millis))
        })
    }

    fn create_index<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let collection = self.0.clone();
        future_into_py(py, async move {
            let report = collection.create_index().await.map_err(error)?;
            Ok((report.nodes, report.scale, report.millis))
        })
    }

    fn rebuild<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let collection = self.0.clone();
        future_into_py(py, async move {
            let report = collection.rebuild().await.map_err(error)?;
            Ok((report.nodes, report.scale, report.millis))
        })
    }

    fn config<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let collection = self.0.clone();
        future_into_py(py, async move {
            let config = collection.config().await.map_err(error)?;
            Ok((
                config.dim,
                config.metric.as_str().to_owned(),
                config.m,
                config.ef_construction,
                config.exact_bytes,
            ))
        })
    }

    fn stats<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let collection = self.0.clone();
        future_into_py(py, async move {
            let stats = collection.stats().await.map_err(error)?;
            Ok(stats_dict_from(&stats))
        })
    }
}

fn stats_dict(stats: &crate::SearchStats) -> Vec<(String, f64)> {
    vec![
        ("exact".to_owned(), if stats.exact { 1.0 } else { 0.0 }),
        ("ef".to_owned(), f64::from(stats.ef)),
        ("visited".to_owned(), f64::from(stats.visited)),
        (
            "recall".to_owned(),
            f64::from(stats.recall_estimate.unwrap_or(-1.0)),
        ),
        (
            "saturated".to_owned(),
            if stats.saturated { 1.0 } else { 0.0 },
        ),
        (
            "filter_walk".to_owned(),
            if stats.filter_walk { 1.0 } else { 0.0 },
        ),
        ("millis".to_owned(), f64::from(stats.millis)),
    ]
}

fn stats_dict_from(stats: &crate::Stats) -> Vec<(String, f64)> {
    vec![
        ("count".to_owned(), stats.count as f64),
        ("dim".to_owned(), stats.dim as f64),
        ("indexed".to_owned(), stats.indexed as f64),
        ("tombstones".to_owned(), stats.tombstones as f64),
        ("exact_bytes".to_owned(), stats.exact_bytes as f64),
        ("arena_bytes".to_owned(), stats.arena_bytes as f64),
        (
            "calibrated".to_owned(),
            if stats.calibrated { 1.0 } else { 0.0 },
        ),
        ("stale".to_owned(), if stats.stale { 1.0 } else { 0.0 }),
        (
            "legacy_lsh".to_owned(),
            if stats.legacy_lsh { 1.0 } else { 0.0 },
        ),
    ]
}

/// Build a collection from the arguments the Python surface takes.
pub(super) fn open(
    database: &crate::Database,
    name: &str,
    dim: Option<usize>,
    metric: Option<&str>,
    exact_bytes: Option<usize>,
) -> PyResult<Vectors> {
    let mut options = crate::VectorOptions {
        dim,
        ..Default::default()
    };
    if let Some(exact_bytes) = exact_bytes {
        options.exact_bytes = exact_bytes;
    }
    if let Some(metric) = metric {
        options.metric = Metric::parse(metric).map_err(error)?;
    }
    options.explicit = dim.is_some() || metric.is_some() || exact_bytes.is_some();
    let collection = if options.explicit {
        database.vectors_with(name, options)
    } else {
        database.vectors(name)
    };
    collection.map_err(error)
}

/// The same for a transaction scope.
pub(super) fn open_scoped(
    session: &crate::Session,
    name: &str,
    dim: Option<usize>,
    metric: Option<&str>,
    exact_bytes: Option<usize>,
) -> PyResult<Vectors> {
    let mut options = crate::VectorOptions {
        dim,
        ..Default::default()
    };
    if let Some(exact_bytes) = exact_bytes {
        options.exact_bytes = exact_bytes;
    }
    if let Some(metric) = metric {
        options.metric = Metric::parse(metric).map_err(error)?;
    }
    options.explicit = dim.is_some() || metric.is_some() || exact_bytes.is_some();
    let collection = if options.explicit {
        session.vectors_with(name, options)
    } else {
        session.vectors(name)
    };
    collection.map_err(error)
}
