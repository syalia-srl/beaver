//! Bounded raw SQL on the engine's one connection.
//!
//! This module is the implementation behind `Database::sql_execute` and the
//! matching session methods. It deliberately does not open a connection and it
//! does not expose transaction control: a caller always lands on the connection
//! lease the managers use, and a session call joins that session's transaction.

use crate::{Error, Result};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::{ToSql, ToSqlOutput, Value, ValueRef};
use rusqlite::{Connection, ErrorCode, Statement, ffi};
use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

mod spool;
#[cfg(target_arch = "wasm32")]
pub(crate) use spool::{SLOTS as SPOOL_SLOTS, check_recovery as check_spool_recovery};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn open_flags() -> rusqlite::OpenFlags {
    use rusqlite::OpenFlags;
    (OpenFlags::default() - OpenFlags::SQLITE_OPEN_NO_MUTEX) | OpenFlags::SQLITE_OPEN_FULL_MUTEX
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn configure_read_only(mut connection: Connection) -> Result<Connection> {
    connection.pragma_update(None, "query_only", true)?;
    connection.busy_handler(Some(crate::sqlite_busy))?;
    Ok(connection)
}

/// One SQLite value on the way in or out of a raw statement.
#[derive(Clone, Debug, PartialEq)]
pub enum SqlParam {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl ToSql for SqlParam {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(match self {
            Self::Null => ToSqlOutput::Owned(Value::Null),
            Self::Integer(value) => ToSqlOutput::Owned(Value::Integer(*value)),
            Self::Real(value) => ToSqlOutput::Owned(Value::Real(*value)),
            Self::Text(value) => ToSqlOutput::Borrowed(ValueRef::Text(value.as_bytes())),
            Self::Blob(value) => ToSqlOutput::Borrowed(ValueRef::Blob(value)),
        })
    }
}

impl From<i64> for SqlParam {
    fn from(value: i64) -> Self {
        Self::Integer(value)
    }
}

impl From<f64> for SqlParam {
    fn from(value: f64) -> Self {
        Self::Real(value)
    }
}

impl From<&str> for SqlParam {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<String> for SqlParam {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<Vec<u8>> for SqlParam {
    fn from(value: Vec<u8>) -> Self {
        Self::Blob(value)
    }
}

/// Parameters for one statement: either a positional sequence or named values.
///
/// A statement uses one form or the other. `SqlArguments::default()` is the
/// empty set for a statement without placeholders.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SqlArguments {
    pub positional: Vec<SqlParam>,
    pub named: Vec<(String, SqlParam)>,
}

impl SqlArguments {
    pub fn positional(values: impl IntoIterator<Item = SqlParam>) -> Self {
        Self {
            positional: values.into_iter().collect(),
            named: Vec::new(),
        }
    }

    pub fn named(values: impl IntoIterator<Item = (String, SqlParam)>) -> Self {
        Self {
            positional: Vec::new(),
            named: values.into_iter().collect(),
        }
    }
}

impl From<Vec<SqlParam>> for SqlArguments {
    fn from(positional: Vec<SqlParam>) -> Self {
        Self {
            positional,
            named: Vec::new(),
        }
    }
}

impl From<()> for SqlArguments {
    fn from((): ()) -> Self {
        Self::default()
    }
}

/// What one raw statement produced.
///
/// `columns` is empty for a statement that returned no rows. `changes` is
/// SQLite's changed-row count for the last statement, and `last_insert_rowid`
/// is the connection's value after the statement ran.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SqlRows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<SqlParam>>,
    pub changes: u64,
    pub rowcount: Option<u64>,
    pub last_insert_rowid: i64,
}

type Authorizer = for<'r> fn(AuthContext<'r>) -> Authorization;

fn allow_local(context: AuthContext<'_>) -> Authorization {
    match context.action {
        // The owning session finishes a transaction, never a raw statement.
        AuthAction::Transaction { .. } | AuthAction::Savepoint { .. } => Authorization::Deny,
        // One engine, one file. An attached database would be a second writer
        // reached through this connection.
        AuthAction::Attach { .. } | AuthAction::Detach { .. } => Authorization::Deny,
        // Engine pragmas are not application state, and a value can change the
        // journal, durability or schema of the shared file. A short list of
        // introspection pragmas is read-only even when it carries a table or
        // index name.
        AuthAction::Pragma {
            pragma_name,
            pragma_value,
        } if !read_only_pragma(pragma_name)
            && (pragma_value.is_some()
                || !matches!(
                    pragma_name.to_ascii_lowercase().as_str(),
                    "user_version"
                        | "schema_version"
                        | "application_id"
                        | "journal_mode"
                        | "journal_size_limit"
                        | "busy_timeout"
                        | "synchronous"
                        | "foreign_keys"
                        | "query_only"
                        | "encoding"
                        | "data_version"
                        | "page_size"
                )) =>
        {
            Authorization::Deny
        }
        AuthAction::AlterTable { database_name, .. } if database_name == "temp" => {
            Authorization::Deny
        }
        AuthAction::Function { function_name }
            if function_name.eq_ignore_ascii_case("load_extension") =>
        {
            Authorization::Deny
        }
        AuthAction::Insert { table_name }
        | AuthAction::Delete { table_name }
        | AuthAction::DropTable { table_name }
        | AuthAction::CreateTable { table_name } => guarded_table(table_name),
        AuthAction::Update { table_name, .. } | AuthAction::AlterTable { table_name, .. } => {
            guarded_table(table_name)
        }
        AuthAction::CreateIndex {
            index_name,
            table_name,
        }
        | AuthAction::DropIndex {
            index_name,
            table_name,
        } => {
            if guarded_table(table_name) == Authorization::Deny {
                Authorization::Deny
            } else {
                guarded_name(index_name)
            }
        }
        // A TEMP object that shadows a beaver table changes the unqualified
        // name every manager resolves on this one connection.
        AuthAction::CreateTempIndex {
            index_name,
            table_name,
        } => {
            if guarded_table(table_name) == Authorization::Deny {
                Authorization::Deny
            } else {
                guarded_name(index_name)
            }
        }
        AuthAction::CreateTempTable { table_name } => guarded_table(table_name),
        AuthAction::CreateTempTrigger {
            trigger_name,
            table_name,
        } => {
            if guarded_table(table_name) == Authorization::Deny {
                Authorization::Deny
            } else {
                guarded_name(trigger_name)
            }
        }
        AuthAction::CreateTempView { view_name } => guarded_name(view_name),
        AuthAction::CreateTrigger {
            trigger_name,
            table_name,
        }
        | AuthAction::DropTrigger {
            trigger_name,
            table_name,
        } => {
            if guarded_table(table_name) == Authorization::Deny {
                Authorization::Deny
            } else {
                guarded_name(trigger_name)
            }
        }
        AuthAction::CreateVtable {
            table_name,
            module_name: _,
        }
        | AuthAction::DropVtable {
            table_name,
            module_name: _,
        } => guarded_table(table_name),
        AuthAction::CreateView { .. }
        | AuthAction::DropTempIndex { .. }
        | AuthAction::DropTempTable { .. }
        | AuthAction::DropTempTrigger { .. }
        | AuthAction::DropTempView { .. }
        | AuthAction::DropView { .. }
        | AuthAction::Select
        | AuthAction::Read { .. }
        | AuthAction::Function { .. }
        | AuthAction::Recursive
        | AuthAction::Pragma { .. } => Authorization::Allow,
        _ => Authorization::Deny,
    }
}

fn read_only_pragma(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "collation_list"
            | "compile_options"
            | "database_list"
            | "foreign_key_list"
            | "freelist_count"
            | "function_list"
            | "index_info"
            | "index_list"
            | "index_xinfo"
            | "integrity_check"
            | "module_list"
            | "page_count"
            | "pragma_list"
            | "quick_check"
            | "table_info"
            | "table_xinfo"
    )
}

fn guarded_table(name: &str) -> Authorization {
    if name.to_ascii_lowercase().starts_with("__beaver_") {
        Authorization::Deny
    } else {
        Authorization::Allow
    }
}

fn guarded_name(name: &str) -> Authorization {
    if name.to_ascii_lowercase().starts_with("__beaver_") {
        Authorization::Deny
    } else {
        Authorization::Allow
    }
}

/// Raw SQL is the only caller that turns SQLite's read-only and authorizer
/// failures into the bounded API's typed errors. Keeping this here leaves the
/// open path's `ReadOnlyUnavailable` and `HotJournal` classification intact.
fn raw_error(error: Error) -> Error {
    if let Error::Sql(sqlite) = &error {
        if let rusqlite::Error::SqliteFailure(code, message) = sqlite {
            let detail = message.clone().unwrap_or_else(|| format!("{code:?}"));
            if detail.starts_with("not authorized to use function: ") {
                return Error::SqlDenied(detail);
            }
            match code.code {
                ErrorCode::ReadOnly => return Error::ReadOnly,
                ErrorCode::AuthorizationForStatementDenied => {
                    return Error::SqlDenied(
                        detail
                            .strip_prefix("not authorized: ")
                            .unwrap_or("statement denied")
                            .to_owned(),
                    );
                }
                _ => {}
            }
        }
    }
    error
}

fn with_authorizer<T>(
    connection: &mut Connection,
    operation: impl FnOnce(&mut Connection) -> Result<T>,
) -> Result<T> {
    with_policy(connection, allow_local, operation)
}

fn with_policy<T>(
    connection: &mut Connection,
    policy: impl for<'a> FnMut(AuthContext<'a>) -> Authorization + Send + 'static,
    operation: impl FnOnce(&mut Connection) -> Result<T>,
) -> Result<T> {
    connection.authorizer(Some(policy))?;
    let result = operation(connection);
    let cleared = connection.authorizer(None::<Authorizer>);
    match (result, cleared) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error.into()),
    }
}

fn parameter_key(name: &str) -> &str {
    name.strip_prefix(':')
        .or_else(|| name.strip_prefix('@'))
        .or_else(|| name.strip_prefix('$'))
        .unwrap_or(name)
}

fn bind(statement: &mut Statement<'_>, arguments: &SqlArguments) -> Result<()> {
    let count = statement.parameter_count();
    let names: Vec<_> = (1..=count)
        .map(|index| statement.parameter_name(index).map(str::to_owned))
        .collect();
    bind_values(
        count,
        arguments,
        |index| names[index - 1].clone(),
        |index, value| Ok(statement.raw_bind_parameter(index, value)?),
    )
}

fn bind_values(
    count: usize,
    arguments: &SqlArguments,
    name: impl Fn(usize) -> Option<String>,
    mut set: impl FnMut(usize, &SqlParam) -> Result<()>,
) -> Result<()> {
    if !arguments.named.is_empty() && !arguments.positional.is_empty() {
        return Err(Error::Invalid(
            "SQL parameters must be all positional or all named".into(),
        ));
    }
    if !arguments.named.is_empty() {
        for index in 1..=count {
            let Some(name) = name(index) else {
                return Err(Error::Invalid(
                    "a named parameter mapping cannot fill a positional placeholder".into(),
                ));
            };
            let key = parameter_key(&name);
            let Some((_, value)) = arguments
                .named
                .iter()
                .find(|(candidate, _)| candidate == key || candidate == &name)
            else {
                return Err(Error::Invalid(format!("missing named parameter: {name}")));
            };
            set(index, value)?;
        }
        return Ok(());
    }
    if arguments.positional.len() != count {
        return Err(Error::Invalid(format!(
            "expected {count} SQL parameters, got {}",
            arguments.positional.len()
        )));
    }
    for (index, value) in arguments.positional.iter().enumerate() {
        set(index + 1, value)?;
    }
    Ok(())
}

fn row_value(reference: ValueRef<'_>) -> SqlParam {
    match reference {
        ValueRef::Null => SqlParam::Null,
        ValueRef::Integer(value) => SqlParam::Integer(value),
        ValueRef::Real(value) => SqlParam::Real(value),
        ValueRef::Text(bytes) => SqlParam::Text(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => SqlParam::Blob(bytes.to_vec()),
    }
}

pub(crate) fn execute(
    connection: &mut Connection,
    sql: &str,
    arguments: &SqlArguments,
) -> Result<SqlRows> {
    with_authorizer(connection, |connection| {
        let (columns, rows, changes) = {
            let mut statement = connection.prepare(sql)?;
            bind(&mut statement, arguments)?;
            let columns: Vec<String> = statement
                .column_names()
                .into_iter()
                .map(str::to_owned)
                .collect();
            if columns.is_empty() {
                let changes = statement.raw_execute()?;
                (columns, Vec::new(), changes as u64)
            } else {
                let mut rows = Vec::new();
                {
                    let mut query = statement.raw_query();
                    while let Some(row) = query.next()? {
                        rows.push(
                            (0..columns.len())
                                .map(|index| Ok(row_value(row.get_ref(index)?)))
                                .collect::<Result<Vec<_>>>()?,
                        );
                    }
                }
                (columns, rows, 0)
            }
        };
        Ok(SqlRows {
            columns,
            rows,
            changes,
            rowcount: None,
            last_insert_rowid: connection.last_insert_rowid(),
        })
    })
    .map_err(raw_error)
}

fn dml_policy(classified: Arc<AtomicBool>) -> impl for<'a> FnMut(AuthContext<'a>) -> Authorization {
    move |context| {
        let direct_table = match context.action {
            AuthAction::Insert { table_name }
            | AuthAction::Delete { table_name }
            | AuthAction::Update { table_name, .. } => Some(table_name),
            _ => None,
        };
        if context.accessor.is_none()
            && direct_table.is_some_and(|table| !table.starts_with("sqlite_"))
        {
            classified.store(true, Ordering::Relaxed);
        }
        allow_local(context)
    }
}

fn execute_many(
    connection: &mut Connection,
    sql: &str,
    mut arguments: impl Iterator<Item = Result<SqlArguments>>,
    cancelled: &AtomicBool,
) -> Result<SqlRows> {
    let dml = Arc::new(AtomicBool::new(false));
    with_policy(connection, dml_policy(dml.clone()), |connection| {
        let mut statement = connection.prepare(sql)?;
        if !dml.load(Ordering::Relaxed) {
            return Err(Error::Invalid(
                "executemany requires a DML statement".into(),
            ));
        }
        let mut changes = 0_u64;
        loop {
            crate::check_cancel(cancelled)?;
            let Some(arguments) = arguments.next() else {
                break;
            };
            bind(&mut statement, &arguments?)?;
            {
                let mut rows = statement.raw_query();
                // sqlite3 discards RETURNING rows for executemany.
                while rows.next()?.is_some() {
                    crate::check_cancel(cancelled)?;
                }
            }
            changes += connection.changes();
        }
        drop(statement);
        Ok(SqlRows {
            columns: Vec::new(),
            rows: Vec::new(),
            changes,
            rowcount: Some(changes),
            last_insert_rowid: connection.last_insert_rowid(),
        })
    })
    .map_err(raw_error)
}

pub(crate) fn execute_script(connection: &mut Connection, script: &str) -> Result<SqlRows> {
    with_authorizer(connection, |connection| {
        // rusqlite's execute_batch runs the statements where they are. Unlike
        // Python's sqlite3.executescript it does not commit the caller's open
        // transaction first, so a script inside a managed session stays in it.
        connection.execute_batch(script)?;
        Ok(SqlRows {
            columns: Vec::new(),
            rows: Vec::new(),
            changes: 0,
            rowcount: None,
            last_insert_rowid: connection.last_insert_rowid(),
        })
    })
    .map_err(raw_error)
}

fn interruptible<T>(
    connection: &mut Connection,
    cancelled: &Arc<AtomicBool>,
    closed: Option<Arc<AtomicBool>>,
    operation: impl FnOnce(&mut Connection) -> Result<T>,
) -> Result<T> {
    crate::check_cancel(cancelled)?;
    let flag = cancelled.clone();
    #[cfg(target_arch = "wasm32")]
    let started = crate::Instant::now();
    connection.progress_handler(
        1000,
        Some(move || {
            #[cfg(target_arch = "wasm32")]
            if started.elapsed() >= crate::Duration::from_secs(5) {
                return true;
            }
            flag.load(Ordering::Acquire)
                || closed
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Acquire))
        }),
    )?;
    let result = operation(connection);
    let cleared = connection.progress_handler(0, None::<fn() -> bool>);
    result.and_then(|value| {
        cleared?;
        Ok(value)
    })
}

/// An incremental statement on the engine's connection.
#[derive(Clone)]
pub struct SqlCursor {
    owner: Arc<Mutex<Option<CursorOwner>>>,
    state: Arc<Mutex<CursorState>>,
    closed: Arc<AtomicBool>,
}

#[derive(Clone)]
enum CursorOwner {
    Database(crate::Database),
    Session(crate::Session),
}

#[derive(Default)]
struct CursorState {
    statement: Option<OwnedStatement>,
    spool: Option<spool::Spool>,
    failure: Option<Arc<Error>>,
    pending: Option<Vec<SqlParam>>,
    columns: Vec<String>,
    last_insert_rowid: i64,
    changes: u64,
    writes: bool,
    dml: bool,
}

/// Track write statements without extending a cursor's lifetime.
#[derive(Default)]
pub(crate) struct WriteCursors {
    states: Mutex<Vec<Weak<Mutex<CursorState>>>>,
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) disk_full: AtomicBool,
}

impl WriteCursors {
    fn register(&self, state: &Arc<Mutex<CursorState>>) {
        let mut cursors = self.states.lock().unwrap();
        cursors.retain(|cursor| cursor.strong_count() != 0);
        cursors.push(Arc::downgrade(state));
    }

    pub(crate) fn finish_statements(
        &self,
        connection: &mut Connection,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<()> {
        let mut cursors = self.states.lock().map_err(|_| Error::UnusableConnection)?;
        let mut drain = cursors.drain(..);
        while let Some(cursor) = drain.next() {
            let Some(state) = cursor.upgrade() else {
                continue;
            };
            let mut state = state.lock().map_err(|_| Error::UnusableConnection)?;
            if state.statement.is_none() {
                continue;
            }
            // SQLite refuses SAVEPOINT while a write VM is active. Its
            // RETURNING side effects have already happened at the first step.
            // Finish that same VM, retaining unread rows in delivery order.
            let result = interruptible(connection, cancelled, None, |connection| {
                with_authorizer(connection, |connection| {
                    let writer = spool::Writer::open()?;
                    #[cfg(all(test, target_os = "linux"))]
                    let writer = if self.disk_full.swap(false, Ordering::Relaxed) {
                        writer.inject_disk_full()?
                    } else {
                        writer
                    };
                    state.spool_rows(connection, writer)
                })
            });
            if let Err(error) = result {
                let error = state.fail(error);
                let remaining: Vec<_> = drain.collect();
                *cursors = remaining;
                return Err(Error::SqlDrainFailed(error));
            }
        }
        Ok(())
    }
}

struct OwnedStatement {
    ptr: *mut ffi::sqlite3_stmt,
    _db: crate::Database,
}

// Native engine connections use FULL_MUTEX and the WASM worker is
// single-threaded. The cursor state serializes use
// of the pointer, and prepare/step additionally take the engine lease. The
// database reference keeps the connection alive through finalization.
unsafe impl Send for OwnedStatement {}

impl Drop for OwnedStatement {
    fn drop(&mut self) {
        unsafe { ffi::sqlite3_finalize(self.ptr) };
    }
}

fn sqlite_error(connection: &Connection, code: i32) -> Error {
    let detail = unsafe { CStr::from_ptr(ffi::sqlite3_errmsg(connection.handle())) };
    raw_error(
        rusqlite::Error::SqliteFailure(
            ffi::Error::new(code),
            Some(detail.to_string_lossy().into_owned()),
        )
        .into(),
    )
}

fn only_sql_comments(mut tail: &str) -> bool {
    loop {
        tail = tail.trim_start();
        if let Some(comment) = tail.strip_prefix("--") {
            tail = comment.split_once('\n').map_or("", |(_, rest)| rest);
        } else if let Some(comment) = tail.strip_prefix("/*") {
            tail = comment.split_once("*/").map_or("", |(_, rest)| rest);
        } else {
            return tail.is_empty();
        }
    }
}

fn prepare_cursor(
    connection: &Connection,
    db: crate::Database,
    sql: &str,
    arguments: &SqlArguments,
) -> Result<CursorState> {
    let sql = CString::new(sql).map_err(|_| Error::Invalid("SQL contains a NUL byte".into()))?;
    let mut ptr = std::ptr::null_mut();
    let mut tail = std::ptr::null();
    let code = unsafe {
        ffi::sqlite3_prepare_v2(connection.handle(), sql.as_ptr(), -1, &mut ptr, &mut tail)
    };
    if code != ffi::SQLITE_OK {
        return Err(sqlite_error(connection, code));
    }
    let mut state = CursorState::default();
    if ptr.is_null() {
        return Ok(state);
    }
    state.statement = Some(OwnedStatement {
        ptr,
        _db: db.clone(),
    });
    let tail = unsafe { CStr::from_ptr(tail) };
    if !only_sql_comments(&tail.to_string_lossy()) {
        return Err(Error::Invalid(
            "execute requires exactly one SQL statement".into(),
        ));
    }
    state.writes = unsafe { ffi::sqlite3_stmt_readonly(ptr) == 0 };
    if db.read_only() && state.writes {
        return Err(Error::ReadOnly);
    }
    let count = unsafe { ffi::sqlite3_bind_parameter_count(ptr) } as usize;
    bind_values(
        count,
        arguments,
        |index| {
            let name = unsafe { ffi::sqlite3_bind_parameter_name(ptr, index as i32) };
            (!name.is_null()).then(|| {
                unsafe { CStr::from_ptr(name) }
                    .to_string_lossy()
                    .into_owned()
            })
        },
        |index, value| {
            let index = index as i32;
            let code = unsafe {
                match value {
                    SqlParam::Null => ffi::sqlite3_bind_null(ptr, index),
                    SqlParam::Integer(value) => ffi::sqlite3_bind_int64(ptr, index, *value),
                    SqlParam::Real(value) => ffi::sqlite3_bind_double(ptr, index, *value),
                    SqlParam::Text(value) => ffi::sqlite3_bind_text64(
                        ptr,
                        index,
                        value.as_ptr().cast(),
                        value.len() as u64,
                        ffi::SQLITE_TRANSIENT(),
                        ffi::SQLITE_UTF8 as u8,
                    ),
                    SqlParam::Blob(value) => ffi::sqlite3_bind_blob64(
                        ptr,
                        index,
                        value.as_ptr().cast(),
                        value.len() as u64,
                        ffi::SQLITE_TRANSIENT(),
                    ),
                }
            };
            if code == ffi::SQLITE_OK {
                Ok(())
            } else {
                Err(sqlite_error(connection, code))
            }
        },
    )?;
    let count = unsafe { ffi::sqlite3_column_count(ptr) };
    for index in 0..count {
        let name = unsafe { ffi::sqlite3_column_name(ptr, index) };
        if name.is_null() {
            return Err(sqlite_error(connection, ffi::SQLITE_NOMEM));
        }
        state.columns.push(
            unsafe { CStr::from_ptr(name) }
                .to_string_lossy()
                .into_owned(),
        );
    }
    state.pending = state.step(connection)?;
    state.last_insert_rowid = connection.last_insert_rowid();
    Ok(state)
}

impl CursorState {
    fn step(&mut self, connection: &Connection) -> Result<Option<Vec<SqlParam>>> {
        let Some(statement) = &self.statement else {
            return Ok(None);
        };
        let ptr = statement.ptr;
        let code = unsafe { ffi::sqlite3_step(ptr) };
        match code {
            ffi::SQLITE_ROW => (0..self.columns.len())
                .map(|index| read_column(connection, ptr, index as i32))
                .collect::<Result<Vec<_>>>()
                .map(Some),
            ffi::SQLITE_DONE => {
                if self.writes {
                    self.changes = connection.changes();
                }
                self.statement = None;
                Ok(None)
            }
            _ => {
                let error = sqlite_error(connection, code);
                self.statement = None;
                Err(error)
            }
        }
    }

    fn spool_rows(&mut self, connection: &Connection, mut file: spool::Writer) -> Result<()> {
        let mut count = 0;
        while let Some(row) = self.pending.take() {
            file.write_row(row)?;
            count += 1;
            self.pending = self.step(connection)?;
        }
        self.spool = Some(file.finish(count)?);
        Ok(())
    }

    fn release(&mut self) -> Result<()> {
        self.statement = None;
        self.pending = None;
        if let Some(spool) = self.spool.take() {
            spool.close()?;
        }
        Ok(())
    }

    fn fail(&mut self, error: Error) -> Arc<Error> {
        let first = self.failure.get_or_insert_with(|| Arc::new(error)).clone();
        let _ = self.release();
        first
    }

    fn next_row(&mut self, connection: &Connection) -> Result<Option<Vec<SqlParam>>> {
        if let Some(spool) = &mut self.spool {
            let row = spool.next(self.columns.len())?;
            if !spool.has_rows() {
                self.spool.take().unwrap().close()?;
            }
            return Ok(row);
        }
        let row = self.pending.take();
        if row.is_some() {
            self.pending = self.step(connection)?;
        }
        Ok(row)
    }

    fn metadata(&self) -> SqlRows {
        SqlRows {
            columns: self.columns.clone(),
            rows: Vec::new(),
            changes: self.changes,
            rowcount: (self.dml && self.statement.is_none() && self.spool.is_none())
                .then_some(self.changes),
            last_insert_rowid: self.last_insert_rowid,
        }
    }
}

fn read_column(
    connection: &Connection,
    ptr: *mut ffi::sqlite3_stmt,
    index: i32,
) -> Result<SqlParam> {
    // SQLite owns these bytes until the next step. Copy them before that call.
    unsafe {
        let kind = ffi::sqlite3_column_type(ptr, index);
        Ok(match kind {
            ffi::SQLITE_NULL => SqlParam::Null,
            ffi::SQLITE_INTEGER => SqlParam::Integer(ffi::sqlite3_column_int64(ptr, index)),
            ffi::SQLITE_FLOAT => SqlParam::Real(ffi::sqlite3_column_double(ptr, index)),
            _ => {
                let data = if kind == ffi::SQLITE_TEXT {
                    ffi::sqlite3_column_text(ptr, index)
                } else {
                    ffi::sqlite3_column_blob(ptr, index).cast()
                };
                let len = ffi::sqlite3_column_bytes(ptr, index) as usize;
                if data.is_null() && ffi::sqlite3_errcode(connection.handle()) == ffi::SQLITE_NOMEM
                {
                    return Err(sqlite_error(connection, ffi::SQLITE_NOMEM));
                }
                let bytes = if len == 0 {
                    &[]
                } else {
                    std::slice::from_raw_parts(data, len)
                };
                if kind == ffi::SQLITE_TEXT {
                    SqlParam::Text(
                        std::str::from_utf8(bytes)
                            .map_err(|_| Error::Invalid("SQL text is not UTF-8".into()))?
                            .to_owned(),
                    )
                } else {
                    SqlParam::Blob(bytes.to_vec())
                }
            }
        })
    }
}

impl CursorOwner {
    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection, &Arc<AtomicBool>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        match self {
            Self::Database(db) => {
                db.acquire(None, db.timeout, move |mut lease, wait| {
                    #[cfg(not(target_arch = "wasm32"))]
                    return wait.run(|| operation(lease.connection(), &wait.cancelled));
                    #[cfg(target_arch = "wasm32")]
                    return operation(lease.connection(), &wait.cancelled);
                })
                .await
            }
            Self::Session(session) => session.run(operation).await,
        }
    }
}

impl SqlCursor {
    async fn open(
        owner: CursorOwner,
        sql: &str,
        arguments: SqlArguments,
    ) -> Result<(Self, SqlRows)> {
        let db = match &owner {
            CursorOwner::Database(db) => db.clone(),
            CursorOwner::Session(session) => session.database(),
        };
        let sql = sql.to_owned();
        let registry = db.write_cursors.clone();
        let (state, metadata) = owner
            .run(move |connection, cancelled| {
                interruptible(connection, cancelled, None, |connection| {
                    let dml = Arc::new(AtomicBool::new(false));
                    let mut state =
                        with_policy(connection, dml_policy(dml.clone()), |connection| {
                            prepare_cursor(connection, db, &sql, &arguments)
                        })?;
                    state.dml = dml.load(Ordering::Relaxed);
                    let metadata = state.metadata();
                    let writes = state.writes && state.statement.is_some();
                    let state = Arc::new(Mutex::new(state));
                    if writes {
                        registry.register(&state);
                    }
                    Ok((state, metadata))
                })
            })
            .await?;
        let cursor = Self {
            owner: Arc::new(Mutex::new(Some(owner))),
            state,
            closed: Arc::new(AtomicBool::new(false)),
        };
        Ok((cursor, metadata))
    }

    /// Fetch at most 64 rows. Larger requests can fetch successive batches.
    pub async fn fetch(&self, size: usize) -> Result<SqlRows> {
        if let Ok(state) = self.state.try_lock()
            && let Some(error) = &state.failure
        {
            return Err(Error::SqlCursorFailed(error.clone()));
        }
        #[cfg(not(target_arch = "wasm32"))]
        let mut cancellation = FetchCancellation(Some(self.clone()));
        let state = self.state.clone();
        let closed = self.closed.clone();
        let owner = self
            .owner
            .lock()
            .map_err(|_| Error::UnusableConnection)?
            .clone()
            .ok_or(Error::Cancelled)?;
        let result = owner
            .run(move |connection, cancelled| {
                let mut state = state.lock().map_err(|_| Error::UnusableConnection)?;
                if let Some(error) = &state.failure {
                    return Err(Error::SqlCursorFailed(error.clone()));
                }
                crate::check_cancel(&closed)?;
                let result =
                    interruptible(connection, cancelled, Some(closed.clone()), |connection| {
                        with_authorizer(connection, |connection| {
                            let mut rows = Vec::new();
                            for _ in 0..size.min(64) {
                                crate::check_cancel(cancelled)?;
                                crate::check_cancel(&closed)?;
                                let Some(row) = state.next_row(connection)? else {
                                    break;
                                };
                                rows.push(row);
                            }
                            Ok(SqlRows {
                                rows,
                                ..state.metadata()
                            })
                        })
                    });
                result.map_err(|error| {
                    let interrupted = matches!(error, Error::Cancelled)
                        || matches!(&error, Error::Sql(rusqlite::Error::SqliteFailure(code, _))
                            if code.code == ErrorCode::OperationInterrupted);
                    if closed.load(Ordering::Acquire) && interrupted {
                        let _ = state.release();
                        return Error::Cancelled;
                    }
                    Error::SqlCursorFailed(state.fail(error))
                })
            })
            .await;
        #[cfg(not(target_arch = "wasm32"))]
        {
            cancellation.0 = None;
        }
        result
    }

    pub(crate) fn needs_cleanup(&self) -> bool {
        self.state.try_lock().map_or(true, |state| {
            state.statement.is_some() || state.spool.is_some()
        })
    }

    /// Interrupt a running fetch and finalize the cursor.
    pub async fn close(&self) -> Result<()> {
        self.closed.store(true, Ordering::Release);
        let cursor = self.clone();
        crate::work(move || cursor.release()).await
    }

    fn release(&self) -> Result<()> {
        let mut state = self.state.lock().map_err(|_| Error::UnusableConnection)?;
        let cleanup = state.release();
        self.owner
            .lock()
            .map_err(|_| Error::UnusableConnection)?
            .take();
        match &state.failure {
            Some(error) => Err(Error::SqlCursorFailed(error.clone())),
            None => cleanup.map_err(|error| Error::SqlCursorFailed(state.fail(error))),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct FetchCancellation(Option<SqlCursor>);

#[cfg(not(target_arch = "wasm32"))]
impl Drop for FetchCancellation {
    fn drop(&mut self) {
        if let Some(cursor) = self.0.take() {
            cursor.closed.store(true, Ordering::Release);
            tokio::task::spawn_blocking(move || {
                let _ = cursor.release();
            });
        }
    }
}

impl crate::Database {
    #[cfg(feature = "python")]
    pub(crate) async fn checkpoint_raw_sql(&self) -> Result<()> {
        // A binding future may still own a database reference when Python's
        // close returns. Publish any unblocked WAL frames before sealed opens
        // can inspect the main file, without waiting for external readers.
        CursorOwner::Database(self.clone())
            .run(|connection, _| {
                connection.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))?;
                Ok(())
            })
            .await
    }

    /// Open an incremental cursor on the shared connection.
    pub async fn sql_cursor(
        &self,
        sql: &str,
        arguments: SqlArguments,
    ) -> Result<(SqlCursor, SqlRows)> {
        SqlCursor::open(CursorOwner::Database(self.clone()), sql, arguments).await
    }

    /// Run one local SQL statement on this database's connection.
    ///
    /// This is the bounded raw-SQL entry point: it takes the same connection
    /// lease as every manager, so one statement is serialized with the rest of
    /// the database, and it never opens a second handle. Outside a session the
    /// statement keeps SQLite's autocommit behaviour. See this module for the
    /// denied surface (transaction control, `ATTACH`, pragma writes and writes
    /// to `__beaver_*` tables).
    pub async fn sql_execute(&self, sql: &str, arguments: SqlArguments) -> Result<SqlRows> {
        let sql = sql.to_owned();
        CursorOwner::Database(self.clone())
            .run(move |connection, cancelled| {
                interruptible(connection, cancelled, None, |connection| {
                    execute(connection, &sql, &arguments)
                })
            })
            .await
    }

    /// Run one local SQL statement once per argument set.
    pub async fn sql_executemany(
        &self,
        sql: &str,
        arguments: Vec<SqlArguments>,
    ) -> Result<SqlRows> {
        self.sql_executemany_iter(sql, arguments.into_iter().map(Ok))
            .await
    }

    pub(crate) async fn sql_executemany_iter(
        &self,
        sql: &str,
        arguments: impl Iterator<Item = Result<SqlArguments>> + Send + 'static,
    ) -> Result<SqlRows> {
        let sql = sql.to_owned();
        CursorOwner::Database(self.clone())
            .run(move |connection, cancelled| {
                interruptible(connection, cancelled, None, |connection| {
                    execute_many(connection, &sql, arguments, cancelled)
                })
            })
            .await
    }

    /// Run a local SQL script on this database's connection.
    ///
    /// The script runs in place. It does not issue an implicit commit before
    /// its first statement, and inside a managed transaction every statement
    /// stays in that transaction.
    pub async fn sql_executescript(&self, script: &str) -> Result<SqlRows> {
        let script = script.to_owned();
        CursorOwner::Database(self.clone())
            .run(move |connection, cancelled| {
                interruptible(connection, cancelled, None, |connection| {
                    execute_script(connection, &script)
                })
            })
            .await
    }
}

impl crate::Session {
    /// Open an incremental cursor on the shared connection.
    pub async fn sql_cursor(
        &self,
        sql: &str,
        arguments: SqlArguments,
    ) -> Result<(SqlCursor, SqlRows)> {
        SqlCursor::open(CursorOwner::Session(self.borrowed()), sql, arguments).await
    }

    /// Run one local SQL statement in this session's transaction.
    ///
    /// A root transaction and a nested scope both use the same SQLite
    /// transaction. A failed or cancelled statement leaves the owning context
    /// manager to roll the transaction back; it does not commit.
    pub async fn sql_execute(&self, sql: &str, arguments: SqlArguments) -> Result<SqlRows> {
        let sql = sql.to_owned();
        self.run(move |connection, cancelled| {
            interruptible(connection, cancelled, None, |connection| {
                execute(connection, &sql, &arguments)
            })
        })
        .await
    }

    /// Run one local SQL statement once per argument set in this session.
    pub async fn sql_executemany(
        &self,
        sql: &str,
        arguments: Vec<SqlArguments>,
    ) -> Result<SqlRows> {
        self.sql_executemany_iter(sql, arguments.into_iter().map(Ok))
            .await
    }

    pub(crate) async fn sql_executemany_iter(
        &self,
        sql: &str,
        arguments: impl Iterator<Item = Result<SqlArguments>> + Send + 'static,
    ) -> Result<SqlRows> {
        let sql = sql.to_owned();
        self.run(move |connection, cancelled| {
            interruptible(connection, cancelled, None, |connection| {
                execute_many(connection, &sql, arguments, cancelled)
            })
        })
        .await
    }

    /// Run a local SQL script in this session's transaction.
    pub async fn sql_executescript(&self, script: &str) -> Result<SqlRows> {
        let script = script.to_owned();
        self.run(move |connection, cancelled| {
            interruptible(connection, cancelled, None, |connection| {
                execute_script(connection, &script)
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory() -> Connection {
        Connection::open_in_memory().unwrap()
    }

    #[test]
    fn positions_and_named_values_bind_without_a_connection_owner() {
        let mut connection = memory();
        connection
            .execute_batch("CREATE TABLE app(value TEXT, amount REAL, data BLOB)")
            .unwrap();
        let arguments = SqlArguments::positional(vec![
            SqlParam::Text("one".into()),
            SqlParam::Real(1.5),
            SqlParam::Blob(vec![0, 1, 2]),
        ]);
        execute(
            &mut connection,
            "INSERT INTO app(value, amount, data) VALUES (?1, ?2, ?3)",
            &arguments,
        )
        .unwrap();
        let named = SqlArguments::named(vec![
            ("value".into(), SqlParam::Text("two".into())),
            ("amount".into(), SqlParam::Real(2.5)),
            ("data".into(), SqlParam::Null),
        ]);
        execute(
            &mut connection,
            "INSERT INTO app(value, amount, data) VALUES (:value, :amount, :data)",
            &named,
        )
        .unwrap();
        let rows = execute(
            &mut connection,
            "SELECT value, amount, data FROM app ORDER BY value",
            &SqlArguments::default(),
        )
        .unwrap();
        assert_eq!(rows.rows.len(), 2);
        assert_eq!(rows.rows[0][0], SqlParam::Text("one".into()));
        assert_eq!(rows.rows[0][2], SqlParam::Blob(vec![0, 1, 2]));
        assert_eq!(rows.rows[1][2], SqlParam::Null);
    }

    #[test]
    fn a_wrong_parameter_count_is_a_value_error_not_a_statement_error() {
        let mut connection = memory();
        let error = execute(
            &mut connection,
            "SELECT ?1, ?2",
            &SqlArguments::positional(vec![SqlParam::Integer(1)]),
        )
        .unwrap_err();
        assert!(matches!(error, Error::Invalid(_)), "{error}");
    }

    #[test]
    fn transaction_control_and_attaches_are_denied() {
        let mut connection = memory();
        for sql in [
            "BEGIN",
            "COMMIT",
            "ROLLBACK",
            "SAVEPOINT x",
            "ATTACH ':memory:' AS x",
        ] {
            let error = execute(&mut connection, sql, &SqlArguments::default()).unwrap_err();
            assert!(matches!(error, Error::SqlDenied(_)), "{sql}: {error}");
        }
    }

    #[test]
    fn manager_tables_and_pragma_writes_are_denied() {
        let mut connection = memory();
        connection
            .execute_batch("CREATE TABLE __beaver_probe__(x)")
            .unwrap();
        let insert = execute(
            &mut connection,
            "INSERT INTO __beaver_probe__(x) VALUES (1)",
            &SqlArguments::default(),
        )
        .unwrap_err();
        assert!(matches!(insert, Error::SqlDenied(_)), "{insert}");
        let pragma = execute(
            &mut connection,
            "PRAGMA journal_mode = DELETE",
            &SqlArguments::default(),
        )
        .unwrap_err();
        assert!(matches!(pragma, Error::SqlDenied(_)), "{pragma}");
        execute(
            &mut connection,
            "PRAGMA table_info(app)",
            &SqlArguments::default(),
        )
        .unwrap();
    }
}
