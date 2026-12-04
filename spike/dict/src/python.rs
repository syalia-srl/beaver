use super::*;

mod backup;
mod blobs;
mod channels;
mod docs;
mod events;
mod graphs;
mod lists;
mod locks;
mod logs;
mod migrate;
mod queues;
mod sketches;
mod sqlite;
mod vectors;
use crate::python_runtime::{future_into_py, shutdown};
use blobs::PyBlob;
use channels::PyChannel;
use docs::PyDocs;
use events::PyEvents;
use graphs::PyGraph;
use lists::{PyList, validate_list_json};
use locks::PyLock;
use logs::PyLog;
use pyo3::{
    conversion::IntoPyObjectExt,
    create_exception,
    exceptions::{
        PyFileExistsError, PyFileNotFoundError, PyIndexError, PyKeyError, PyOSError,
        PyOverflowError, PyPermissionError, PyRuntimeError, PyTimeoutError, PyTypeError,
        PyValueError,
    },
    prelude::*,
    types::{
        PyBool, PyByteArray, PyBytes, PyFloat, PyInt, PyList as PyListObject, PyMapping,
        PyMemoryView, PyString, PyTuple,
    },
};
use queues::PyQueue;
use serde_json::Value;
use sketches::PySketch;
use std::io::{BufReader, Read};
use vectors::PyVectors;

create_exception!(_native, CredentialError, PyValueError);
create_exception!(_native, TransactionTimeoutError, PyTimeoutError);
create_exception!(_native, SnapshotConflictError, PyRuntimeError);
create_exception!(_native, SessionClosedError, PyRuntimeError);
create_exception!(_native, BeaverIncompatibleSchemaError, PyRuntimeError);
create_exception!(_native, BeaverReadOnlyError, PyRuntimeError);
create_exception!(_native, PublishedNotDurable, PyOSError);
create_exception!(_native, AmbiguousSourceError, BeaverReadOnlyError);

create_exception!(_native, UnindexableFieldError, PyTypeError);

create_exception!(_native, SqlSpoolLimitError, PyOSError);

fn error(e: Error) -> PyErr {
    let kind = match &e {
        Error::SqlCursorFailed(cause) | Error::SqlDrainFailed(cause) => cause.as_ref(),
        other => other,
    };
    let message = e.to_string();
    match kind {
        Error::SqlSpoolLimit(_) => SqlSpoolLimitError::new_err(message),
        Error::QueueEmpty => PyIndexError::new_err(message),
        Error::QueueTimeout => PyTimeoutError::new_err(message),
        Error::ListIndex(_) => PyIndexError::new_err(message),
        Error::Missing(key) => PyKeyError::new_err(key.clone()),
        Error::Invalid(_) | Error::InvalidTtl | Error::ReservedNamespace(_) | Error::Json(_) => {
            PyValueError::new_err(message)
        }
        Error::UnindexableField {
            kind,
            name,
            item_key,
            field,
            value_type,
            ..
        } => Python::attach(|py| {
            let err = UnindexableFieldError::new_err(message);
            let instance = err.value(py);
            for (attr, value) in [
                ("kind", kind.as_str()),
                ("name", name.as_str()),
                ("item_key", item_key.as_str()),
                ("field", field.as_str()),
                ("value_type", value_type),
            ] {
                if let Err(error) = instance.setattr(attr, value) {
                    return error;
                }
            }
            err
        }),
        Error::SqlDenied(_) => PyPermissionError::new_err(message),
        Error::Sql(rusqlite::Error::MultipleStatement) => PyValueError::new_err(message),
        Error::CredentialsRequired
        | Error::IncorrectCredentials
        | Error::SecurityMetadata
        | Error::PlaintextDictionary
        | Error::Ciphertext => CredentialError::new_err(message),
        Error::UnsupportedSchema(_) | Error::LegacySchema(_) => {
            BeaverIncompatibleSchemaError::new_err(message)
        }
        Error::DestinationExists(_) => PyFileExistsError::new_err(message),
        Error::PublishedNotDurable(_) => PublishedNotDurable::new_err(message),
        Error::ReadOnly | Error::ReadOnlyUnavailable(_) | Error::HotJournal(_) => {
            BeaverReadOnlyError::new_err(message)
        }
        Error::AmbiguousSource(_) => AmbiguousSourceError::new_err(message),
        Error::LockTimeout => TransactionTimeoutError::new_err(message),
        Error::SnapshotConflict => SnapshotConflictError::new_err(message),
        Error::SessionClosed => SessionClosedError::new_err(message),
        Error::BusClosed => SessionClosedError::new_err(message),
        Error::Io(e) => {
            if let Some(python) = e.get_ref().and_then(|cause| cause.downcast_ref::<PyErr>()) {
                return Python::attach(|py| python.clone_ref(py));
            }
            match e.kind() {
                std::io::ErrorKind::NotFound => PyFileNotFoundError::new_err(message),
                std::io::ErrorKind::PermissionDenied => PyPermissionError::new_err(message),
                _ => PyOSError::new_err(message),
            }
        }
        _ => PyRuntimeError::new_err(message),
    }
}

fn duration(seconds: f64) -> PyResult<Duration> {
    Duration::try_from_secs_f64(seconds)
        .map_err(|_| PyValueError::new_err("timeout must be finite and non-negative"))
}

fn parse(raw: &str) -> PyResult<Value> {
    crate::parse_json(raw).map_err(|e| error(e.into()))
}

fn data_format(format: &str) -> PyResult<Format> {
    match format {
        "json" => Ok(Format::Json),
        "jsonl" => Ok(Format::JsonLines),
        _ => Err(PyValueError::new_err("format must be 'json' or 'jsonl'")),
    }
}

#[pyclass]
struct PySqlCursor(SqlCursor);

impl Drop for PySqlCursor {
    fn drop(&mut self) {
        if self.0.needs_cleanup() {
            let cursor = self.0.clone();
            pyo3_async_runtimes::tokio::get_runtime().spawn(async move {
                let _ = cursor.close().await;
            });
        }
    }
}

#[pymethods]
impl PySqlCursor {
    fn fetch<'py>(&self, py: Python<'py>, size: usize) -> PyResult<Bound<'py, PyAny>> {
        let cursor = self.0.clone();
        future_into_py(py, async move { cursor.fetch(size).await.map_err(error) })
    }

    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let cursor = self.0.clone();
        future_into_py(py, async move { cursor.close().await.map_err(error) })
    }
}

fn sql_param_to_py<'py>(py: Python<'py>, value: SqlParam) -> PyResult<Bound<'py, PyAny>> {
    match value {
        SqlParam::Null => Ok(py.None().into_bound(py)),
        SqlParam::Integer(value) => value.into_bound_py_any(py),
        SqlParam::Real(value) => value.into_bound_py_any(py),
        SqlParam::Text(value) => value.into_bound_py_any(py),
        SqlParam::Blob(value) => Ok(PyBytes::new(py, &value).into_any()),
    }
}

impl<'py> IntoPyObject<'py> for SqlRows {
    type Target = PyTuple;
    type Output = Bound<'py, PyTuple>;
    type Error = PyErr;

    fn into_pyobject(self, py: Python<'py>) -> std::result::Result<Self::Output, Self::Error> {
        let columns = PyListObject::new(py, self.columns)?;
        let rows = PyListObject::empty(py);
        for row in self.rows {
            let values = PyListObject::empty(py);
            for value in row {
                values.append(sql_param_to_py(py, value)?)?;
            }
            rows.append(values)?;
        }
        PyTuple::new(
            py,
            [
                columns.into_any(),
                rows.into_any(),
                self.changes.into_bound_py_any(py)?,
                self.last_insert_rowid.into_bound_py_any(py)?,
                self.rowcount.into_bound_py_any(py)?,
            ],
        )
    }
}

fn sql_param(value: &Bound<'_, PyAny>) -> PyResult<SqlParam> {
    if value.is_none() {
        return Ok(SqlParam::Null);
    }
    if let Ok(boolean) = value.downcast::<PyBool>() {
        return Ok(SqlParam::Integer(boolean.is_true() as i64));
    }
    if let Ok(integer) = value.downcast::<PyInt>() {
        return integer
            .extract::<i64>()
            .map(SqlParam::Integer)
            .map_err(|_| PyOverflowError::new_err("SQL integer parameter is out of range"));
    }
    if let Ok(real) = value.downcast::<PyFloat>() {
        return Ok(SqlParam::Real(real.value()));
    }
    if let Ok(text) = value.downcast::<PyString>() {
        return Ok(SqlParam::Text(text.to_str()?.to_owned()));
    }
    if let Ok(bytes) = value.downcast::<PyBytes>() {
        return Ok(SqlParam::Blob(bytes.as_bytes().to_vec()));
    }
    if let Ok(bytes) = value.downcast::<PyByteArray>() {
        return Ok(SqlParam::Blob(bytes.to_vec()));
    }
    if value.is_instance_of::<PyMemoryView>() {
        return value
            .extract::<Vec<u8>>()
            .map(SqlParam::Blob)
            .map_err(|_| PyTypeError::new_err("SQL memoryview parameter is not byte-shaped"));
    }
    Err(PyTypeError::new_err(
        "SQL parameter must be None, bool, int, float, str, bytes, bytearray or memoryview",
    ))
}

fn sql_arguments(value: &Bound<'_, PyAny>) -> PyResult<SqlArguments> {
    if value.is_none() {
        return Ok(SqlArguments::default());
    }
    if let Ok(mapping) = value.downcast::<PyMapping>() {
        let items = mapping.items()?;
        let mut named = Vec::with_capacity(items.len());
        for index in 0..items.len() {
            let pair = items.get_item(index)?;
            let key: String = pair.get_item(0)?.extract()?;
            named.push((key, sql_param(&pair.get_item(1)?)?));
        }
        return Ok(SqlArguments {
            positional: Vec::new(),
            named,
        });
    }
    if value.is_instance_of::<PyString>()
        || value.is_instance_of::<PyBytes>()
        || value.is_instance_of::<PyByteArray>()
    {
        return Err(PyTypeError::new_err(
            "SQL parameters must be a sequence or a mapping",
        ));
    }
    let mut positional = Vec::new();
    for value in value.try_iter()? {
        positional.push(sql_param(&value?)?);
    }
    Ok(SqlArguments {
        positional,
        named: Vec::new(),
    })
}

fn sql_many_arguments(
    value: &Bound<'_, PyAny>,
) -> PyResult<impl Iterator<Item = Result<SqlArguments>> + Send + 'static> {
    let iterator = if value.is_none() {
        None
    } else {
        Some(value.try_iter()?.unbind())
    };
    Ok(std::iter::from_fn(move || {
        Python::attach(|py| {
            iterator.as_ref()?.bind(py).clone().next().map(|value| {
                value
                    .and_then(|value| sql_arguments(&value))
                    .map_err(|error| Error::Io(std::io::Error::other(error)))
            })
        })
    }))
}

#[pyclass]
struct Db(Database);

#[pyfunction(name = "is_system_name")]
fn py_is_system_name(name: &str) -> bool {
    crate::is_system_name(name)
}

#[pyfunction]
#[pyo3(signature = (path, timeout=None, synchronous=false, read_only=false, sealed=false))]
fn open_db(
    py: Python<'_>,
    path: String,
    timeout: Option<f64>,
    synchronous: bool,
    read_only: bool,
    sealed: bool,
) -> PyResult<Bound<'_, PyAny>> {
    let timeout = timeout.map(duration).transpose()?;
    if sealed && !read_only {
        return Err(PyValueError::new_err(
            "sealed=True is a read-only contract; pass read_only=True",
        ));
    }
    if path != ":memory:" {
        sqlite::require_shared_image(py)?;
    }
    future_into_py(py, async move {
        let opened = if sealed {
            match timeout {
                Some(timeout) => Database::open_sealed_read_only_with_timeout(path, timeout).await,
                None => Database::open_sealed_read_only(path).await,
            }
        } else if read_only {
            match timeout {
                Some(timeout) => Database::open_read_only_with_timeout(path, timeout).await,
                None => Database::open_read_only(path).await,
            }
        } else {
            Database::open_with_synchronous(path, timeout, synchronous).await
        };
        opened.map(Db).map_err(error)
    })
}

type PyFieldIndex = (String, bool, bool, u64);
type PyIndexReport = std::collections::BTreeMap<(String, String), Vec<PyFieldIndex>>;

fn index_report(
    reports: std::collections::BTreeMap<(String, String), Vec<crate::FieldIndex>>,
) -> PyIndexReport {
    reports
        .into_iter()
        .map(|(key, fields)| (key, fields.into_iter().map(field_index_row).collect()))
        .collect()
}

fn field_index_row(index: crate::FieldIndex) -> PyFieldIndex {
    (index.field, index.declared, index.complete, index.rows)
}

#[pymethods]
impl Db {
    fn backup<'py>(
        &self,
        py: Python<'py>,
        destination: String,
        cancel: &migrate::MigrationCancel,
    ) -> PyResult<Bound<'py, PyAny>> {
        sqlite::require_shared_image(py)?;
        let db = self.0.clone();
        let cancel = cancel.cancellation.clone();
        future_into_py(py, async move {
            db.backup_with(destination, &cancel)
                .await
                .map_err(backup::copy_error)
        })
    }

    fn checkpoint<'py>(&self, py: Python<'py>, mode: &str) -> PyResult<Bound<'py, PyAny>> {
        let mode = match mode.to_ascii_lowercase().as_str() {
            "passive" => CheckpointMode::Passive,
            "full" => CheckpointMode::Full,
            "restart" => CheckpointMode::Restart,
            "truncate" => CheckpointMode::Truncate,
            _ => return Err(PyValueError::new_err("invalid WAL checkpoint mode")),
        };
        let db = self.0.clone();
        future_into_py(py, async move {
            let result = db.checkpoint(mode).await.map_err(error)?;
            Ok((result.busy, result.log_frames, result.checkpointed_frames))
        })
    }

    fn indexes<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            owner.indexes().await.map(index_report).map_err(error)
        })
    }

    fn subscribe(&self, py: Python<'_>, name: &str) -> PyResult<channels::PySubscription> {
        py.detach(|| self.0.channel(name)?.subscribe_now())
            .map(|subscription| channels::PySubscription(std::sync::Arc::new(subscription)))
            .map_err(error)
    }

    /// Whether this handle was opened read-only.
    fn read_only(&self) -> bool {
        self.0.read_only()
    }

    fn flush_sketches<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let db = self.0.clone();
        future_into_py(py, async move { db.flush_sketches().await.map_err(error) })
    }

    fn checkpoint_raw_sql<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let db = self.0.clone();
        future_into_py(
            py,
            async move { db.checkpoint_raw_sql().await.map_err(error) },
        )
    }

    #[pyo3(signature = (sql, parameters=None))]
    fn sql_cursor<'py>(
        &self,
        py: Python<'py>,
        sql: String,
        parameters: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let arguments = match parameters {
            Some(parameters) => sql_arguments(parameters)?,
            None => SqlArguments::default(),
        };
        let owner = self.0.clone();
        future_into_py(py, async move {
            let (cursor, metadata) = owner.sql_cursor(&sql, arguments).await.map_err(error)?;
            Ok((PySqlCursor(cursor), metadata))
        })
    }

    #[pyo3(signature = (sql, parameters=None))]
    fn sql_execute<'py>(
        &self,
        py: Python<'py>,
        sql: String,
        parameters: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let arguments = match parameters {
            Some(parameters) => sql_arguments(parameters)?,
            None => SqlArguments::default(),
        };
        let database = self.0.clone();
        future_into_py(py, async move {
            database.sql_execute(&sql, arguments).await.map_err(error)
        })
    }

    fn sql_executemany<'py>(
        &self,
        py: Python<'py>,
        sql: String,
        parameters: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let arguments = sql_many_arguments(parameters)?;
        let database = self.0.clone();
        future_into_py(py, async move {
            database
                .sql_executemany_iter(&sql, arguments)
                .await
                .map_err(error)
        })
    }

    fn sql_executescript<'py>(
        &self,
        py: Python<'py>,
        script: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let database = self.0.clone();
        future_into_py(py, async move {
            database.sql_executescript(&script).await.map_err(error)
        })
    }

    /// The SQLite synchronous level: 1 for NORMAL, 2 for FULL.
    fn synchronous<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let database = self.0.clone();
        future_into_py(
            py,
            async move { database.synchronous().await.map_err(error) },
        )
    }

    fn list(&self, name: &str) -> PyList {
        PyList(self.0.list(name))
    }

    fn queue(&self, name: &str) -> PyResult<PyQueue> {
        self.0.queue(name).map(PyQueue).map_err(error)
    }

    fn blob(&self, name: &str) -> PyResult<PyBlob> {
        self.0.blob(name).map(PyBlob).map_err(error)
    }

    fn channel(&self, name: &str) -> PyResult<PyChannel> {
        self.0.channel(name).map(PyChannel).map_err(error)
    }

    fn events(&self, topic: &str) -> PyResult<PyEvents> {
        self.0.events(topic).map(PyEvents).map_err(error)
    }

    /// Enable automatic mutation events for `topic` in this process, as
    /// accessing `manager.events` did in 2.5. Idempotent and cheap.
    fn mark_events(&self, topic: &str) -> PyResult<()> {
        self.0.events(topic).map(|_| ()).map_err(error)
    }

    fn graph(&self, name: &str) -> PyResult<PyGraph> {
        self.0.graph(name).map(PyGraph).map_err(error)
    }

    #[pyo3(signature = (name, timeout=None, lock_ttl=60.0, poll_interval=0.1))]
    fn lock(
        &self,
        name: &str,
        timeout: Option<f64>,
        lock_ttl: f64,
        poll_interval: f64,
    ) -> PyResult<PyLock> {
        let options = LockOptions {
            timeout: timeout.map(duration).transpose()?,
            lock_ttl: duration(lock_ttl)?,
            poll_interval: duration(poll_interval)?,
        };
        self.0.lock_with(name, options).map(PyLock).map_err(error)
    }

    fn docs(&self, name: &str) -> PyResult<PyDocs> {
        self.0.docs(name).map(PyDocs).map_err(error)
    }

    #[pyo3(signature = (name, capacity=None, membership=None, count=None, encoding=None, flush_every=None))]
    fn sketch(
        &self,
        name: &str,
        capacity: Option<u64>,
        membership: Option<f64>,
        count: Option<f64>,
        encoding: Option<&str>,
        flush_every: Option<u64>,
    ) -> PyResult<PySketch> {
        let options = sketches::options(capacity, membership, count, encoding, flush_every)?;
        self.0.sketch(name, options).map(PySketch).map_err(error)
    }

    #[pyo3(signature = (name, dim=None, metric=None, exact_bytes=None))]
    fn vectors(
        &self,
        name: &str,
        dim: Option<usize>,
        metric: Option<&str>,
        exact_bytes: Option<usize>,
    ) -> PyResult<PyVectors> {
        vectors::open(&self.0, name, dim, metric, exact_bytes).map(PyVectors)
    }

    #[pyo3(signature = (name, indexed=None))]
    fn log(&self, name: &str, indexed: Option<Vec<String>>) -> PyResult<PyLog> {
        match indexed {
            Some(fields) => self.0.indexed_log(name, fields),
            None => self.0.log(name),
        }
        .map(PyLog)
        .map_err(error)
    }

    #[pyo3(signature = (write, timeout=None))]
    fn transaction<'py>(
        &self,
        py: Python<'py>,
        write: bool,
        timeout: Option<f64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let db = self.0.clone();
        let timeout = timeout.map(duration).transpose()?;
        future_into_py(py, async move {
            match timeout {
                Some(timeout) => db.session_with_timeout(Some(write), timeout).await,
                None => db.session(Some(write)).await,
            }
            .map(Tx)
            .map_err(error)
        })
    }

    fn dict(&self, name: &str) -> Dict {
        Dict(self.0.dict(name))
    }

    fn encrypted_dict<'py>(
        &self,
        py: Python<'py>,
        name: String,
        secret: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let db = self.0.clone();
        future_into_py(py, async move {
            db.encrypted_dict(&name, secret)
                .await
                .map(Dict)
                .map_err(error)
        })
    }
}

#[pyclass]
struct Tx(Session);

#[pymethods]
impl Tx {
    fn indexes<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            owner.indexes().await.map(index_report).map_err(error)
        })
    }

    fn list(&self, name: &str) -> PyList {
        PyList(self.0.list(name))
    }

    fn queue(&self, name: &str) -> PyResult<PyQueue> {
        self.0.queue(name).map(PyQueue).map_err(error)
    }

    fn blob(&self, name: &str) -> PyResult<PyBlob> {
        self.0.blob(name).map(PyBlob).map_err(error)
    }

    fn channel(&self, name: &str) -> PyResult<PyChannel> {
        self.0.channel(name).map(PyChannel).map_err(error)
    }

    fn events(&self, topic: &str) -> PyResult<PyEvents> {
        self.0.events(topic).map(PyEvents).map_err(error)
    }

    /// Enable automatic mutation events for `topic` in this process, as
    /// accessing `manager.events` did in 2.5. Idempotent and cheap.
    fn mark_events(&self, topic: &str) -> PyResult<()> {
        self.0.events(topic).map(|_| ()).map_err(error)
    }

    #[pyo3(signature = (sql, parameters=None))]
    fn sql_cursor<'py>(
        &self,
        py: Python<'py>,
        sql: String,
        parameters: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let arguments = match parameters {
            Some(parameters) => sql_arguments(parameters)?,
            None => SqlArguments::default(),
        };
        let owner = self.0.clone();
        future_into_py(py, async move {
            let (cursor, metadata) = owner.sql_cursor(&sql, arguments).await.map_err(error)?;
            Ok((PySqlCursor(cursor), metadata))
        })
    }

    #[pyo3(signature = (sql, parameters=None))]
    fn sql_execute<'py>(
        &self,
        py: Python<'py>,
        sql: String,
        parameters: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let arguments = match parameters {
            Some(parameters) => sql_arguments(parameters)?,
            None => SqlArguments::default(),
        };
        let tx = self.0.clone();
        future_into_py(py, async move {
            tx.sql_execute(&sql, arguments).await.map_err(error)
        })
    }

    fn sql_executemany<'py>(
        &self,
        py: Python<'py>,
        sql: String,
        parameters: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let arguments = sql_many_arguments(parameters)?;
        let tx = self.0.clone();
        future_into_py(py, async move {
            tx.sql_executemany_iter(&sql, arguments)
                .await
                .map_err(error)
        })
    }

    fn sql_executescript<'py>(
        &self,
        py: Python<'py>,
        script: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let tx = self.0.clone();
        future_into_py(py, async move {
            tx.sql_executescript(&script).await.map_err(error)
        })
    }

    fn graph(&self, name: &str) -> PyResult<PyGraph> {
        self.0.graph(name).map(PyGraph).map_err(error)
    }

    #[pyo3(signature = (name, timeout=None, lock_ttl=60.0, poll_interval=0.1))]
    fn lock(
        &self,
        name: &str,
        timeout: Option<f64>,
        lock_ttl: f64,
        poll_interval: f64,
    ) -> PyResult<PyLock> {
        let options = LockOptions {
            timeout: timeout.map(duration).transpose()?,
            lock_ttl: duration(lock_ttl)?,
            poll_interval: duration(poll_interval)?,
        };
        self.0.lock_with(name, options).map(PyLock).map_err(error)
    }

    fn docs(&self, name: &str) -> PyResult<PyDocs> {
        self.0.docs(name).map(PyDocs).map_err(error)
    }

    #[pyo3(signature = (name, capacity=None, membership=None, count=None, encoding=None, flush_every=None))]
    fn sketch(
        &self,
        name: &str,
        capacity: Option<u64>,
        membership: Option<f64>,
        count: Option<f64>,
        encoding: Option<&str>,
        flush_every: Option<u64>,
    ) -> PyResult<PySketch> {
        let options = sketches::options(capacity, membership, count, encoding, flush_every)?;
        self.0.sketch(name, options).map(PySketch).map_err(error)
    }

    #[pyo3(signature = (name, dim=None, metric=None, exact_bytes=None))]
    fn vectors(
        &self,
        name: &str,
        dim: Option<usize>,
        metric: Option<&str>,
        exact_bytes: Option<usize>,
    ) -> PyResult<PyVectors> {
        vectors::open_scoped(&self.0, name, dim, metric, exact_bytes).map(PyVectors)
    }

    #[pyo3(signature = (name, indexed=None))]
    fn log(&self, name: &str, indexed: Option<Vec<String>>) -> PyResult<PyLog> {
        match indexed {
            Some(fields) => self.0.indexed_log(name, fields),
            None => self.0.log(name),
        }
        .map(PyLog)
        .map_err(error)
    }

    fn nested<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let tx = self.0.clone();
        future_into_py(py, async move { tx.nested().await.map(Tx).map_err(error) })
    }

    fn dict(&self, name: &str) -> Dict {
        Dict(self.0.dict(name))
    }

    fn encrypted_dict<'py>(
        &self,
        py: Python<'py>,
        name: String,
        secret: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let tx = self.0.clone();
        future_into_py(py, async move {
            tx.encrypted_dict(&name, secret)
                .await
                .map(Dict)
                .map_err(error)
        })
    }

    fn finish<'py>(&self, py: Python<'py>, commit: bool) -> PyResult<Bound<'py, PyAny>> {
        let tx = self.0.clone();
        future_into_py(py, async move { tx.finish(commit).await.map_err(error) })
    }
}

fn parse_set_entries(entries: Vec<(String, String, Option<f64>)>) -> PyResult<Vec<SetEntry>> {
    entries
        .into_iter()
        .map(|(key, raw, ttl)| Ok((key, parse(&raw)?, ttl)))
        .collect()
}

#[pyclass]
struct Dict(Dictionary);

#[pymethods]
impl Dict {
    /// 2.5's public ``is_system``; the list lives in the Rust core.
    fn is_system(&self) -> bool {
        self.0.is_system()
    }

    fn in_session(&self, tx: &Tx) -> Dict {
        Dict(self.0.in_session(&tx.0))
    }

    fn set<'py>(
        &self,
        py: Python<'py>,
        key: String,
        value: String,
        ttl: Option<f64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let dict = self.0.clone();
        let value = parse(&value)?;
        future_into_py(py, async move {
            dict.set(&key, value, ttl).await.map_err(error)
        })
    }

    #[pyo3(signature = (key, held=None))]
    fn get<'py>(
        &self,
        py: Python<'py>,
        key: String,
        held: Option<PyRef<'_, locks::PyLock>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let dict = self.0.clone();
        let held = held.map(|lock| lock.0.clone());
        future_into_py(py, async move {
            let value = match held {
                Some(lock) => dict.get_under_lock(&key, lock).await,
                None => dict.get(&key).await,
            };
            value.map(|value| value.to_string()).map_err(error)
        })
    }

    fn delete<'py>(&self, py: Python<'py>, key: String) -> PyResult<Bound<'py, PyAny>> {
        let dict = self.0.clone();
        future_into_py(py, async move { dict.delete(&key).await.map_err(error) })
    }

    fn contains<'py>(&self, py: Python<'py>, key: String) -> PyResult<Bound<'py, PyAny>> {
        let dict = self.0.clone();
        future_into_py(py, async move { dict.contains(&key).await.map_err(error) })
    }

    fn count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let dict = self.0.clone();
        future_into_py(py, async move { dict.count().await.map_err(error) })
    }

    fn clear<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let dict = self.0.clone();
        future_into_py(py, async move { dict.clear().await.map_err(error) })
    }

    fn set_batch<'py>(
        &self,
        py: Python<'py>,
        entries: Vec<(String, String, Option<f64>)>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let dict = self.0.clone();
        let entries = parse_set_entries(entries)?;
        future_into_py(
            py,
            async move { dict.set_batch(entries).await.map_err(error) },
        )
    }

    fn try_unleased_batch<'py>(
        &self,
        py: Python<'py>,
        entries: Vec<(String, String, Option<f64>)>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let dict = self.0.clone();
        let entries = parse_set_entries(entries)?;
        future_into_py(py, async move {
            dict.try_unleased_batch(entries).await.map_err(error)
        })
    }

    fn keys_page<'py>(
        &self,
        py: Python<'py>,
        after: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let dict = self.0.clone();
        future_into_py(py, async move {
            dict.keys_page(after.as_deref(), PageSize::DEFAULT)
                .await
                .map_err(error)
        })
    }

    fn items_page<'py>(
        &self,
        py: Python<'py>,
        after: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let dict = self.0.clone();
        future_into_py(py, async move {
            let page = dict
                .items_page(after.as_deref(), PageSize::DEFAULT)
                .await
                .map_err(error)?;
            Ok(page
                .into_iter()
                .map(|(key, value)| (key, value.to_string()))
                .collect::<Vec<_>>())
        })
    }

    fn export_file<'py>(
        &self,
        py: Python<'py>,
        format: &str,
        path: std::path::PathBuf,
    ) -> PyResult<Bound<'py, PyAny>> {
        let dict = self.0.clone();
        let format = data_format(format)?;
        future_into_py(py, async move {
            dict.export_file(format, path).await.map_err(error)
        })
    }

    fn import_stream<'py>(
        &self,
        py: Python<'py>,
        format: &str,
        strategy: &str,
        reader: Py<PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let dict = self.0.clone();
        let format = data_format(format)?;
        let strategy = load_strategy(strategy)?;
        future_into_py(py, async move {
            dict.import(format, strategy, stream_input(reader))
                .await
                .map_err(error)
        })
    }
}

fn load_strategy(strategy: &str) -> PyResult<LoadStrategy> {
    match strategy {
        "append" => Ok(LoadStrategy::Append),
        "overwrite" => Ok(LoadStrategy::Overwrite),
        _ => Err(PyValueError::new_err(
            "strategy must be 'append' or 'overwrite'",
        )),
    }
}

fn stream_input(reader: Py<PyAny>) -> BufReader<StreamReader> {
    BufReader::new(StreamReader {
        reader,
        pending: std::io::Cursor::new(Vec::new()),
    })
}

// The engine invokes synchronous reads on its blocking worker. Leftover UTF-8
// bytes are retained when a text read produces more bytes than the Rust buffer.
struct StreamReader {
    reader: Py<PyAny>,
    pending: std::io::Cursor<Vec<u8>>,
}

impl Read for StreamReader {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        let count = self.pending.read(output)?;
        if count != 0 {
            return Ok(count);
        }
        let bytes = Python::attach(|py| {
            let chunk = self.reader.bind(py).call_method1("read", (output.len(),))?;
            if let Ok(bytes) = chunk.cast::<PyBytes>() {
                Ok(bytes.as_bytes().to_vec())
            } else {
                chunk.extract::<String>().map(String::into_bytes)
            }
        })
        .map_err(std::io::Error::other)?;
        self.pending = std::io::Cursor::new(bytes);
        self.pending.read(output)
    }
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.py()
        .import("atexit")?
        .call_method1("register", (wrap_pyfunction!(shutdown, m)?,))?;
    m.add_function(wrap_pyfunction!(open_db, m)?)?;
    m.add_function(wrap_pyfunction!(backup::restore, m)?)?;
    m.add_function(wrap_pyfunction!(py_is_system_name, m)?)?;
    m.add_class::<migrate::MigrationCancel>()?;
    m.add(
        "MigrationCancelled",
        m.py().get_type::<migrate::MigrationCancelled>(),
    )?;
    m.add_function(wrap_pyfunction!(migrate::plan_legacy_migration, m)?)?;
    m.add_function(wrap_pyfunction!(migrate::migrate_legacy_database, m)?)?;
    m.add_function(wrap_pyfunction!(migrate::recover_real_lists, m)?)?;
    m.add_function(wrap_pyfunction!(validate_list_json, m)?)?;
    let py = m.py();
    for (name, exception) in [
        (
            "SnapshotConflictError",
            py.get_type::<SnapshotConflictError>(),
        ),
        ("CredentialError", py.get_type::<CredentialError>()),
        (
            "TransactionTimeoutError",
            py.get_type::<TransactionTimeoutError>(),
        ),
        ("SessionClosedError", py.get_type::<SessionClosedError>()),
        (
            "BeaverIncompatibleSchemaError",
            py.get_type::<BeaverIncompatibleSchemaError>(),
        ),
        (
            "AmbiguousSourceError",
            py.get_type::<AmbiguousSourceError>(),
        ),
        ("BeaverReadOnlyError", py.get_type::<BeaverReadOnlyError>()),
        ("SqlSpoolLimitError", py.get_type::<SqlSpoolLimitError>()),
        ("PublishedNotDurable", py.get_type::<PublishedNotDurable>()),
        (
            "UnindexableFieldError",
            py.get_type::<UnindexableFieldError>(),
        ),
    ] {
        m.add(name, exception)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyo3::types::PyModule;

    #[test]
    fn empty_stream_read_does_not_call_python_or_consume_pending_bytes() {
        Python::initialize();
        Python::attach(|py| {
            let reader = PyModule::from_code(
                py,
                c"def read(size):\n    return b'y'",
                c"reader.py",
                c"reader",
            )
            .unwrap();
            let mut stream = StreamReader {
                reader: reader.into_any().unbind(),
                pending: std::io::Cursor::new(vec![b'x']),
            };
            assert_eq!(stream.read(&mut []).unwrap(), 0);
            let mut output = [0];
            assert_eq!(stream.read(&mut output).unwrap(), 1);
            assert_eq!(output, [b'x']);
            assert_eq!(stream.read(&mut output).unwrap(), 1);
            assert_eq!(output, [b'y']);
        });
    }
}
