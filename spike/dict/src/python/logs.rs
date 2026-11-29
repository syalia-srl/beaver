use super::{data_format, error, future_into_py, load_strategy, parse, stream_input};
use crate::{CancelToken, Filter, Log, LogCursor, LogRange, Operator, Order};
use async_lock::Mutex as AsyncMutex;
use pyo3::{exceptions::PyValueError, prelude::*};
use std::{sync::Arc, time::Duration};

#[pyclass]
pub(super) struct PyLog(pub Log);

fn compile_filters(values: Vec<(String, String, String)>) -> PyResult<Vec<Filter>> {
    values
        .into_iter()
        .map(|(path, operator, value)| {
            Ok(Filter {
                path,
                operator: Operator::parse(&operator).map_err(error)?,
                value: parse(&value)?,
            })
        })
        .collect()
}

fn interval(seconds: f64) -> PyResult<Duration> {
    if seconds.is_nan() || seconds < 0.0 {
        return Err(PyValueError::new_err(
            "poll interval must be a non-negative duration",
        ));
    }
    Duration::try_from_secs_f64(seconds)
        .map_err(|_| PyValueError::new_err("poll interval is too large"))
}

#[pymethods]
impl PyLog {
    fn append_raw<'py>(
        &self,
        py: Python<'py>,
        raw: String,
        timestamp: Option<f64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let log = self.0.clone();
        future_into_py(py, async move {
            log.append_raw(raw, timestamp).await.map_err(error)
        })
    }

    fn append_batch_raw<'py>(
        &self,
        py: Python<'py>,
        entries: Vec<(String, Option<f64>)>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let log = self.0.clone();
        let entries = entries
            .into_iter()
            .map(|(raw, timestamp)| (timestamp, raw))
            .collect();
        future_into_py(py, async move {
            log.append_batch_raw(entries).await.map_err(error)
        })
    }

    fn load_raw<'py>(
        &self,
        py: Python<'py>,
        strategy: &str,
        entries: Vec<(String, Option<f64>)>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let log = self.0.clone();
        let strategy = load_strategy(strategy)?;
        let entries = entries
            .into_iter()
            .map(|(raw, timestamp)| (timestamp, raw))
            .collect();
        future_into_py(py, async move {
            log.load_raw(strategy, entries).await.map_err(error)
        })
    }

    #[pyo3(signature = (start, end, limit, offset, order, filters))]
    fn range_raw<'py>(
        &self,
        py: Python<'py>,
        start: Option<f64>,
        end: Option<f64>,
        limit: Option<u64>,
        offset: Option<u64>,
        order: &str,
        filters: Vec<(String, String, String)>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let log = self.0.clone();
        let query = LogRange {
            start,
            end,
            limit,
            offset,
            order: Order::parse(order).map_err(error)?,
            filters: compile_filters(filters)?,
        };
        future_into_py(py, async move {
            log.range_raw(query)
                .await
                .map(|items| {
                    items
                        .into_iter()
                        .map(|item| (item.timestamp, item.data))
                        .collect::<Vec<_>>()
                })
                .map_err(error)
        })
    }

    fn indexes<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let log = self.0.clone();
        future_into_py(py, async move {
            log.indexes()
                .await
                .map(|indexes| {
                    indexes
                        .into_iter()
                        .map(|index| (index.field, index.declared, index.complete, index.rows))
                        .collect::<Vec<_>>()
                })
                .map_err(error)
        })
    }

    fn explain<'py>(
        &self,
        py: Python<'py>,
        filters: Vec<(String, String, String)>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let log = self.0.clone();
        let filters = compile_filters(filters)?;
        future_into_py(py, async move {
            log.explain(&filters)
                .await
                .map(|plan| (plan.indexed, plan.scanned, plan.estimated_rows))
                .map_err(error)
        })
    }

    fn reindex<'py>(
        &self,
        py: Python<'py>,
        fields: Option<Vec<String>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let log = self.0.clone();
        future_into_py(py, async move { log.reindex(fields).await.map_err(error) })
    }

    fn count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let log = self.0.clone();
        future_into_py(py, async move { log.count().await.map_err(error) })
    }

    fn clear<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let log = self.0.clone();
        future_into_py(py, async move { log.clear().await.map_err(error) })
    }

    fn export_file<'py>(
        &self,
        py: Python<'py>,
        format: &str,
        path: std::path::PathBuf,
    ) -> PyResult<Bound<'py, PyAny>> {
        let log = self.0.clone();
        let format = data_format(format)?;
        future_into_py(py, async move {
            log.export_file(format, path).await.map_err(error)
        })
    }

    fn import_stream<'py>(
        &self,
        py: Python<'py>,
        format: &str,
        strategy: &str,
        reader: Py<PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let log = self.0.clone();
        let format = data_format(format)?;
        let strategy = load_strategy(strategy)?;
        future_into_py(py, async move {
            log.load(format, strategy, stream_input(reader))
                .await
                .map_err(error)
        })
    }

    fn live(&self, poll_interval: f64) -> PyResult<PyLogCursor> {
        let interval = interval(poll_interval)?;
        let cursor = self.0.live(interval);
        let stop = cursor.token();
        Ok(PyLogCursor {
            cursor: Arc::new(AsyncMutex::new(cursor)),
            stop,
        })
    }
}

#[pyclass]
pub(super) struct PyLogCursor {
    cursor: Arc<AsyncMutex<LogCursor>>,
    stop: CancelToken,
}

#[pymethods]
impl PyLogCursor {
    fn next_raw<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let cursor = self.cursor.clone();
        future_into_py(py, async move {
            let mut cursor = cursor.lock().await;
            cursor
                .next_raw()
                .await
                .map(|item| item.map(|item| (item.timestamp, item.data)))
                .map_err(error)
        })
    }

    fn next_decoded<'py>(
        &self,
        py: Python<'py>,
        decoder: Py<PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let cursor = self.cursor.clone();
        future_into_py(py, async move {
            let item = {
                let mut cursor = cursor.lock().await;
                cursor.next_raw().await.map_err(error)?
            };
            match item {
                Some(item) => Python::attach(|py| {
                    decoder
                        .call1(py, (item.data,))
                        .map(|data| Some((item.timestamp, data)))
                }),
                None => Ok(None),
            }
        })
    }

    fn cancel(&self) {
        self.stop.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.stop.is_cancelled()
    }
}
