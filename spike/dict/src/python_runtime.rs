use pyo3::{exceptions::PyRuntimeError, prelude::*};
use pyo3_async_runtimes::{TaskLocals, generic};
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{Mutex, OnceLock},
};
use tokio::{
    runtime::{Builder, Handle, Runtime},
    task::JoinHandle,
};

struct PythonRuntime {
    handle: Handle,
    owner: Mutex<Option<Runtime>>,
}

static RUNTIME: OnceLock<io::Result<PythonRuntime>> = OnceLock::new();

tokio::task_local! {
    static LOCALS: TaskLocals;
}

struct Bridge;

impl generic::Runtime for Bridge {
    type JoinError = tokio::task::JoinError;
    type JoinHandle = JoinHandle<()>;

    fn spawn<F: Future<Output = ()> + Send + 'static>(future: F) -> Self::JoinHandle {
        runtime()
            .expect("runtime initialized by future_into_py")
            .handle
            .spawn(future)
    }

    fn spawn_blocking<F: FnOnce() + Send + 'static>(operation: F) -> Self::JoinHandle {
        runtime()
            .expect("runtime initialized by future_into_py")
            .handle
            .spawn_blocking(operation)
    }
}

impl generic::ContextExt for Bridge {
    fn scope<F, T>(locals: TaskLocals, future: F) -> Pin<Box<dyn Future<Output = T> + Send>>
    where
        F: Future<Output = T> + Send + 'static,
    {
        Box::pin(LOCALS.scope(locals, future))
    }

    fn get_task_locals() -> Option<TaskLocals> {
        LOCALS.try_with(Clone::clone).ok()
    }
}

fn runtime() -> PyResult<&'static PythonRuntime> {
    RUNTIME
        .get_or_init(|| {
            let runtime = Builder::new_multi_thread().enable_all().build()?;
            Ok(PythonRuntime {
                handle: runtime.handle().clone(),
                owner: Mutex::new(Some(runtime)),
            })
        })
        .as_ref()
        .map_err(|error| PyRuntimeError::new_err(error.to_string()))
}

pub(super) fn future_into_py<F, T>(py: Python<'_>, future: F) -> PyResult<Bound<'_, PyAny>>
where
    F: Future<Output = PyResult<T>> + Send + 'static,
    T: for<'py> IntoPyObject<'py> + Send + 'static,
{
    if runtime()?.owner.lock().unwrap().is_none() {
        return Err(PyRuntimeError::new_err(
            "Beaver's Python runtime has shut down",
        ));
    }
    generic::future_into_py::<Bridge, _, _>(py, future)
}

#[pyfunction]
pub(super) fn shutdown(py: Python<'_>) {
    let state =
        RUNTIME.get_or_init(|| Err(io::Error::other("Beaver's Python runtime has shut down")));
    if let Ok(runtime) = state {
        let owner = runtime.owner.lock().unwrap().take();
        // Completion and stream callbacks may still need the GIL. Join all
        // workers while CPython can still safely attach foreign threads.
        py.detach(move || drop(owner));
    }
}
