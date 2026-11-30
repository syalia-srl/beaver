use super::{error, future_into_py};
use crate::{SketchOptions, SketchStore};
use pyo3::prelude::*;

#[pyclass]
pub(super) struct PySketch(pub SketchStore);

#[pymethods]
impl PySketch {
    fn name(&self) -> String {
        self.0.name().to_string()
    }

    fn add<'py>(&self, py: Python<'py>, item: Vec<u8>) -> PyResult<Bound<'py, PyAny>> {
        let sketch = self.0.clone();
        future_into_py(py, async move {
            sketch.add(&item).await.map_err(error)?;
            Ok(())
        })
    }

    fn add_many<'py>(&self, py: Python<'py>, items: Vec<Vec<u8>>) -> PyResult<Bound<'py, PyAny>> {
        let sketch = self.0.clone();
        future_into_py(py, async move {
            sketch.add_many(&items).await.map_err(error)?;
            Ok(())
        })
    }

    #[pyo3(signature = (item, cached=false))]
    fn contains<'py>(
        &self,
        py: Python<'py>,
        item: Vec<u8>,
        cached: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let sketch = self.0.clone();
        future_into_py(py, async move {
            sketch.contains(&item, cached).await.map_err(error)
        })
    }

    #[pyo3(signature = (items, cached=false))]
    fn contains_many<'py>(
        &self,
        py: Python<'py>,
        items: Vec<Vec<u8>>,
        cached: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let sketch = self.0.clone();
        future_into_py(py, async move {
            sketch.contains_many(&items, cached).await.map_err(error)
        })
    }

    fn count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let sketch = self.0.clone();
        future_into_py(py, async move { sketch.count().await.map_err(error) })
    }

    /// One flat dictionary of numbers: counters, sizes and flags as 0 or 1.
    fn stats<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let sketch = self.0.clone();
        future_into_py(py, async move {
            let stats = sketch.stats().await.map_err(error)?;
            Ok(vec![
                ("exists".to_string(), if stats.exists { 1.0 } else { 0.0 }),
                ("bytes".to_string(), stats.bytes as f64),
                ("pending".to_string(), stats.pending as f64),
                ("revision".to_string(), stats.revision as f64),
                ("saturated".to_string(), if stats.saturated { 1.0 } else { 0.0 }),
                ("capacity".to_string(), stats.capacity as f64),
                ("membership_error".to_string(), f64::from(stats.membership_error)),
                ("count_error".to_string(), f64::from(stats.count_error)),
                ("encoding".to_string(), f64::from(stats.encoding)),
                ("bits".to_string(), stats.bits as f64),
                ("probes".to_string(), f64::from(stats.probes)),
                ("fill".to_string(), stats.fill),
                ("false_positive_rate".to_string(), stats.false_positive_rate),
                ("precision".to_string(), f64::from(stats.precision)),
                ("registers".to_string(), stats.registers as f64),
                ("estimate".to_string(), stats.estimate as f64),
            ])
        })
    }

    fn merge<'py>(&self, py: Python<'py>, other: PyRef<'_, PySketch>) -> PyResult<Bound<'py, PyAny>> {
        let sketch = self.0.clone();
        let other = other.0.clone();
        future_into_py(py, async move {
            sketch.merge(&other).await.map_err(error)?;
            Ok(())
        })
    }

    fn flush<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let sketch = self.0.clone();
        future_into_py(py, async move {
            sketch.flush().await.map_err(error)?;
            Ok(())
        })
    }

    fn clear<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let sketch = self.0.clone();
        future_into_py(py, async move {
            sketch.clear().await.map_err(error)?;
            Ok(())
        })
    }

    /// The stored bytes, after flushing anything pending.
    fn to_bytes<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let sketch = self.0.clone();
        future_into_py(py, async move { sketch.bytes().await.map_err(error) })
    }
}

/// Build the options for one sketch.
///
/// No parameters at all means the default sketch: a filter and a counter, both
/// at 1%. Once either of the two is named, the one left out is off, so
/// `sketch("senders", count=0.005)` is a counter with no filter.
pub(super) fn options(
    capacity: Option<u64>,
    membership: Option<f32>,
    count: Option<f32>,
    encoding: Option<&str>,
    flush_every: Option<u64>,
) -> PyResult<SketchOptions> {
    let mut options = SketchOptions::default();
    options.explicit = capacity.is_some() || membership.is_some() || count.is_some();
    if membership.is_some() || count.is_some() {
        // Once either part is named, the other is off: naming only the count
        // must not quietly build a megabyte of filter.
        options.membership = membership;
        options.count = count;
    }
    if let Some(capacity) = capacity {
        options.capacity = capacity;
    }
    match encoding.unwrap_or("raw") {
        "raw" => {}
        "json" => options.encoding = crate::sketch_format::ENCODING_JSON,
        other => {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "unknown sketch encoding {other:?}: use raw or json"
            )));
        }
    }
    if let Some(addends) = flush_every {
        options.flush_every = addends.max(1);
    }
    Ok(options)
}
