use super::{error, future_into_py};
use crate::{EventStream, Events};
use pyo3::prelude::*;
use std::sync::Arc;

#[pyclass]
pub(super) struct PyEvents(pub Events);

#[pyclass]
pub(super) struct PyEventStream(pub Arc<EventStream>);

#[pymethods]
impl PyEvents {
    /// Append one already-serialized envelope. The wheel builds it, so the
    /// released `id` and envelope `timestamp` stay Python's.
    fn emit<'py>(&self, py: Python<'py>, envelope: String) -> PyResult<Bound<'py, PyAny>> {
        let events = self.0.clone();
        future_into_py(py, async move {
            events.emit_raw(&envelope).await.map(|_| ()).map_err(error)
        })
    }

    fn subscribe<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let events = self.0.clone();
        future_into_py(py, async move {
            events
                .subscribe()
                .await
                .map(|stream| PyEventStream(Arc::new(stream)))
                .map_err(error)
        })
    }

    fn topic(&self) -> String {
        self.0.topic().to_owned()
    }
}

#[pymethods]
impl PyEventStream {
    /// The event name and the exact envelope text of the next event.
    fn next<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = self.0.clone();
        future_into_py(py, async move {
            stream
                .next()
                .await
                .map(|record| (record.event, record.raw))
                .map_err(error)
        })
    }

    fn close(&self) {
        self.0.close();
    }

    fn topic(&self) -> String {
        self.0.topic().to_owned()
    }
}
