use super::{data_format, error, future_into_py, load_strategy, stream_input};
use crate::format::read_items;
use crate::json::ListJsonValue;
use crate::{Cancellation, Format, List, ListSlice, check_cancel, parse_list_json, work};
use pyo3::prelude::*;
use serde_json::Value;
use std::io::{BufReader, BufWriter, Seek, Write};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

#[pyclass]
pub(super) struct PyList(pub List);

fn parse(raw: &str) -> PyResult<Value> {
    parse_list_json(raw).map_err(|e| error(e.into()))
}

#[pyfunction]
pub(super) fn validate_list_json(raw: &str) -> PyResult<()> {
    parse(raw).map(|_| ())
}

#[pymethods]
impl PyList {
    fn count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        future_into_py(py, async move { list.count().await.map_err(error) })
    }

    fn get<'py>(&self, py: Python<'py>, index: i64) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        future_into_py(py, async move {
            list.get(index)
                .await
                .map(|value| value.to_string())
                .map_err(error)
        })
    }

    #[pyo3(signature = (start, stop, step))]
    fn get_slice<'py>(
        &self,
        py: Python<'py>,
        start: Option<i64>,
        stop: Option<i64>,
        step: i64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        future_into_py(py, async move {
            list.get_slice(ListSlice { start, stop, step })
                .await
                .map(|values| {
                    values
                        .into_iter()
                        .map(|value| value.to_string())
                        .collect::<Vec<_>>()
                })
                .map_err(error)
        })
    }

    fn snapshot<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        future_into_py(py, async move {
            list.iter()
                .await
                .map(|values| values.map(|value| value.to_string()).collect::<Vec<_>>())
                .map_err(error)
        })
    }

    fn set<'py>(&self, py: Python<'py>, index: i64, raw: &str) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        let value = parse(raw)?;
        future_into_py(
            py,
            async move { list.set(index, value).await.map_err(error) },
        )
    }

    fn delete<'py>(&self, py: Python<'py>, index: i64) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        future_into_py(py, async move { list.delete(index).await.map_err(error) })
    }

    fn push<'py>(&self, py: Python<'py>, raw: &str) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        let value = parse(raw)?;
        future_into_py(py, async move { list.push(value).await.map_err(error) })
    }

    fn prepend<'py>(&self, py: Python<'py>, raw: &str) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        let value = parse(raw)?;
        future_into_py(py, async move { list.prepend(value).await.map_err(error) })
    }

    fn insert<'py>(&self, py: Python<'py>, index: i64, raw: &str) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        let value = parse(raw)?;
        future_into_py(
            py,
            async move { list.insert(index, value).await.map_err(error) },
        )
    }

    fn contains<'py>(&self, py: Python<'py>, raw: &str) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        let value = parse(raw)?;
        future_into_py(py, async move { list.contains(value).await.map_err(error) })
    }

    fn pop<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        future_into_py(py, async move {
            list.pop()
                .await
                .map(|value| value.map(|value| value.to_string()))
                .map_err(error)
        })
    }

    fn deque<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        future_into_py(py, async move {
            list.deque()
                .await
                .map(|value| value.map(|value| value.to_string()))
                .map_err(error)
        })
    }

    fn clear<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        future_into_py(py, async move { list.clear().await.map_err(error) })
    }

    fn write_batch<'py>(
        &self,
        py: Python<'py>,
        pushes: Vec<String>,
        prepends: Vec<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        let parse_all = |values: Vec<String>| {
            values
                .iter()
                .map(|raw| parse(raw))
                .collect::<PyResult<Vec<_>>>()
        };
        let pushes = parse_all(pushes)?;
        let prepends = parse_all(prepends)?;
        future_into_py(py, async move {
            list.write_batch(pushes, prepends).await.map_err(error)
        })
    }

    fn dump_file<'py>(
        &self,
        py: Python<'py>,
        format: &str,
        path: PathBuf,
    ) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        let format = data_format(format)?;
        future_into_py(py, async move {
            list.dump_file(format, path).await.map_err(error)
        })
    }

    #[pyo3(signature = (format, strategy, reader, normalize=None))]
    fn load<'py>(
        &self,
        py: Python<'py>,
        format: &str,
        strategy: &str,
        reader: Py<PyAny>,
        normalize: Option<Py<PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let list = self.0.clone();
        let format = data_format(format)?;
        let strategy = load_strategy(strategy)?;
        let input = stream_input(reader);
        future_into_py(py, async move {
            if let Some(normalize) = normalize {
                let cancellation = Cancellation::new();
                let flag = cancellation.flag();
                let staged = work(move || stage(format, input, normalize, &flag))
                    .await
                    .map_err(error)?;
                list.load(Format::JsonLines, strategy, staged)
                    .await
                    .map_err(error)
            } else {
                list.load(format, strategy, input).await.map_err(error)
            }
        })
    }
}

// Use the engine's strict parser before invoking Pydantic. A private spool keeps
// memory bounded by the current record, and acquires no database write lock.
fn stage(
    format: Format,
    input: impl std::io::BufRead,
    normalize: Py<PyAny>,
    flag: &AtomicBool,
) -> crate::Result<BufReader<std::fs::File>> {
    let mut file = tempfile::tempfile()?;
    {
        let mut output = BufWriter::new(&mut file);
        read_items(format, input, flag, |ListJsonValue(value)| {
            check_cancel(flag)?;
            let raw: String =
                Python::attach(|py| normalize.call1(py, (value.to_string(),))?.extract(py))
                    .map_err(std::io::Error::other)?;
            writeln!(output, "{raw}")?;
            Ok(())
        })?;
        output.flush()?;
    }
    file.rewind()?;
    Ok(BufReader::new(file))
}
