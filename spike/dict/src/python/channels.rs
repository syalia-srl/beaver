use super::{error, future_into_py};
use crate::{Channel, Subscription};
use pyo3::prelude::*;
use std::sync::Arc;

#[pyclass]
pub(super) struct PyChannel(pub Channel);

#[pyclass]
pub(super) struct PySubscription(pub Arc<Subscription>);

#[pymethods]
impl PyChannel {
    /// Append one message: a JSON string, already serialized by the wrapper.
    fn publish<'py>(&self, py: Python<'py>, payload: String) -> PyResult<Bound<'py, PyAny>> {
        let channel = self.0.clone();
        future_into_py(py, async move {
            crate::parse_json(&payload).map_err(|e| error(e.into()))?;
            channel
                .publish_raw(&payload)
                .await
                .map(|_| ())
                .map_err(error)
        })
    }

    #[pyo3(signature = (limit=100))]
    fn history<'py>(&self, py: Python<'py>, limit: i64) -> PyResult<Bound<'py, PyAny>> {
        let channel = self.0.clone();
        future_into_py(py, async move {
            channel
                .history(limit)
                .await
                .map(|messages| {
                    messages
                        .into_iter()
                        .map(|message| (message.timestamp, message.channel, message.payload))
                        .collect::<Vec<_>>()
                })
                .map_err(error)
        })
    }

    fn count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let channel = self.0.clone();
        future_into_py(py, async move { channel.count().await.map_err(error) })
    }

    fn clear<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let channel = self.0.clone();
        future_into_py(py, async move { channel.clear().await.map_err(error) })
    }

    fn listen<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let channel = self.0.clone();
        future_into_py(py, async move {
            channel
                .listen()
                .await
                .map(|subscription| PySubscription(Arc::new(subscription)))
                .map_err(error)
        })
    }
}

#[pymethods]
impl PySubscription {
    /// The timestamp, channel and raw JSON payload of the next message.
    fn next<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let subscription = self.0.clone();
        future_into_py(py, async move {
            subscription
                .next()
                .await
                .map(|message| (message.timestamp, message.channel, message.payload))
                .map_err(error)
        })
    }

    fn close(&self) {
        self.0.close();
    }
}
