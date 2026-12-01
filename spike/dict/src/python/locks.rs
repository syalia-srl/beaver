use super::{Db, Tx, duration, error, future_into_py};
use crate::{Lock, LockOptions};
use pyo3::prelude::*;
use std::time::Duration;

#[pyclass]
pub(super) struct PyLock(pub Lock);

fn options(
    timeout: Option<f64>,
    lock_ttl: Option<f64>,
    poll_interval: Option<f64>,
    base: LockOptions,
) -> PyResult<LockOptions> {
    let lock_ttl = match lock_ttl {
        Some(seconds) => duration(seconds)?,
        None => base.lock_ttl,
    };
    let poll_interval = match poll_interval {
        Some(seconds) => duration(seconds)?,
        None => base.poll_interval,
    };
    Ok(LockOptions {
        timeout: timeout.map(duration).transpose()?.or(base.timeout),
        lock_ttl,
        poll_interval,
    })
}

#[pymethods]
impl PyLock {
    #[pyo3(signature = (timeout=None, lock_ttl=None, poll_interval=None, block=true))]
    fn acquire<'py>(
        &self,
        py: Python<'py>,
        timeout: Option<f64>,
        lock_ttl: Option<f64>,
        poll_interval: Option<f64>,
        block: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = options(timeout, lock_ttl, poll_interval, self.0.options())?;
        let lock = self.0.clone();
        future_into_py(py, async move {
            lock.acquire_with(options, block).await.map_err(error)
        })
    }

    fn release<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let lock = self.0.clone();
        future_into_py(py, async move { lock.release().await.map_err(error) })
    }

    #[pyo3(signature = (lock_ttl=None))]
    fn renew<'py>(&self, py: Python<'py>, lock_ttl: Option<f64>) -> PyResult<Bound<'py, PyAny>> {
        let ttl: Option<Duration> = lock_ttl.map(duration).transpose()?;
        let lock = self.0.clone();
        future_into_py(py, async move { lock.renew(ttl).await.map_err(error) })
    }

    fn clear<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let lock = self.0.clone();
        future_into_py(py, async move { lock.clear().await.map_err(error) })
    }

    fn acquired(&self) -> bool {
        self.0.acquired()
    }

    /// Re-scope this handle to a database without changing its waiter id.
    /// A database other than the one this handle came from is refused.
    fn bind_db(&self, db: &Db) -> PyResult<()> {
        self.0.in_database(&db.0).map_err(error)
    }

    /// Re-scope this handle to a transaction without changing its waiter id.
    /// The transaction must belong to this handle's database, and the handle
    /// must not have an operation in flight.
    fn bind_tx(&self, tx: &Tx) -> PyResult<()> {
        self.0.in_session(&tx.0).map_err(error)
    }
}
