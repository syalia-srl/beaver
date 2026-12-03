use super::{error, future_into_py, load_strategy};
use crate::Queue;
use pyo3::{exceptions::PyValueError, prelude::*};
use std::time::Duration;

#[pyclass]
pub(super) struct PyQueue(pub Queue);

/// Convert a Python timeout (seconds) to the engine's optional duration.
///
/// The released client treats nonpositive timeouts as "make exactly one
/// attempt", so they become `Duration::ZERO` (the engine's single-attempt
/// marker). Positive infinity means no deadline. NaN has no ordering and is
/// rejected. A finite value too large for `Duration` is rejected as well.
fn queue_timeout(seconds: f64) -> PyResult<Option<Duration>> {
    if seconds.is_nan() {
        return Err(PyValueError::new_err("timeout must not be NaN"));
    }
    if seconds == f64::INFINITY {
        return Ok(None);
    }
    if seconds <= 0.0 {
        return Ok(Some(Duration::ZERO));
    }
    Duration::try_from_secs_f64(seconds)
        .map(Some)
        .map_err(|_| PyValueError::new_err("timeout is too large for a duration"))
}

/// A nonblocking get ignores its timeout entirely, matching the released API.
fn wait_timeout(block: bool, seconds: Option<f64>) -> PyResult<Option<Duration>> {
    match (block, seconds) {
        (false, _) | (true, None) => Ok(None),
        (true, Some(seconds)) => queue_timeout(seconds),
    }
}

fn py_decoder(
    callable: Py<PyAny>,
) -> impl Fn(&str) -> crate::Result<Py<PyAny>> + Send + Sync + 'static {
    move |raw| {
        Python::attach(|py| {
            callable
                .call1(py, (raw,))
                .map_err(|error| crate::Error::Io(std::io::Error::other(error)))
        })
    }
}

#[pymethods]
impl PyQueue {
    fn put_raw<'py>(
        &self,
        py: Python<'py>,
        raw: String,
        priority: f64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let queue = self.0.clone();
        future_into_py(py, async move {
            queue.put_raw(raw, priority).await.map_err(error)
        })
    }

    fn peek_raw<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let queue = self.0.clone();
        future_into_py(py, async move {
            queue
                .peek_raw()
                .await
                .map(|item| item.map(|item| (item.priority, item.timestamp, item.data)))
                .map_err(error)
        })
    }

    #[pyo3(signature = (block, timeout=None))]
    fn get_raw<'py>(
        &self,
        py: Python<'py>,
        block: bool,
        timeout: Option<f64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let queue = self.0.clone();
        let timeout = wait_timeout(block, timeout)?;
        future_into_py(py, async move {
            queue
                .get_raw(block, timeout)
                .await
                .map(|item| (item.priority, item.timestamp, item.data))
                .map_err(error)
        })
    }

    fn get_decoded<'py>(
        &self,
        py: Python<'py>,
        block: bool,
        timeout: Option<f64>,
        decoder: Py<PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let queue = self.0.clone().with_manager_lock();
        let timeout = wait_timeout(block, timeout)?;
        let decode = py_decoder(decoder);
        future_into_py(py, async move {
            queue
                .get_with(block, timeout, decode)
                .await
                .map(|item| (item.priority, item.timestamp, item.data))
                .map_err(error)
        })
    }

    fn count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let queue = self.0.clone();
        future_into_py(py, async move { queue.count().await.map_err(error) })
    }

    fn clear<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let queue = self.0.clone();
        future_into_py(py, async move { queue.clear().await.map_err(error) })
    }

    fn snapshot_raw<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let queue = self.0.clone();
        future_into_py(py, async move {
            queue
                .snapshot_raw()
                .await
                .map(|items| {
                    items
                        .into_iter()
                        .map(|item| (item.priority, item.timestamp, item.data))
                        .collect::<Vec<_>>()
                })
                .map_err(error)
        })
    }

    fn load_raw<'py>(
        &self,
        py: Python<'py>,
        strategy: &str,
        items: Vec<(f64, String)>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let queue = self.0.clone();
        let strategy = load_strategy(strategy)?;
        future_into_py(py, async move {
            queue.load_raw(strategy, items).await.map_err(error)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeouts_follow_the_released_client() {
        assert_eq!(queue_timeout(f64::INFINITY).unwrap(), None);
        assert_eq!(queue_timeout(0.0).unwrap(), Some(Duration::ZERO));
        assert_eq!(queue_timeout(-1.5).unwrap(), Some(Duration::ZERO));
        assert_eq!(queue_timeout(-f64::INFINITY).unwrap(), Some(Duration::ZERO));
        assert_eq!(
            queue_timeout(1.25).unwrap(),
            Some(Duration::from_secs_f64(1.25))
        );
        assert!(queue_timeout(f64::NAN).is_err());
        assert!(queue_timeout(f64::MAX).is_err());
        assert_eq!(wait_timeout(false, Some(f64::NAN)).unwrap(), None);
        assert_eq!(wait_timeout(true, None).unwrap(), None);
    }
}
