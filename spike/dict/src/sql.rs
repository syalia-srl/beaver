//! Bounded raw SQL on the engine's one connection.
//!
//! This module is the implementation behind `Database::sql_execute` and the
//! matching session methods. It deliberately does not open a connection and it
//! does not expose transaction control: a caller always lands on the connection
//! lease the managers use, and a session call joins that session's transaction.

use crate::{Error, Result};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::{ToSql, ToSqlOutput, Value, ValueRef};
use rusqlite::{Connection, ErrorCode, Statement};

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
            pragma_value: Some(_),
        } if !read_only_pragma(pragma_name) => Authorization::Deny,
        AuthAction::Insert { table_name }
        | AuthAction::Delete { table_name }
        | AuthAction::DropTable { table_name }
        | AuthAction::CreateTable { table_name } => guarded_table(table_name),
        AuthAction::Update { table_name, .. }
        | AuthAction::AlterTable { table_name, .. } => guarded_table(table_name),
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
        | AuthAction::Reindex { .. }
        | AuthAction::Analyze { .. }
        | AuthAction::Function { .. }
        | AuthAction::Recursive
        | AuthAction::Unknown { .. } => Authorization::Allow,
        _ => Authorization::Allow,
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
    connection.authorizer(Some(allow_local))?;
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
    if !arguments.named.is_empty() && !arguments.positional.is_empty() {
        return Err(Error::Invalid(
            "SQL parameters must be all positional or all named".into(),
        ));
    }
    if !arguments.named.is_empty() {
        for index in 1..=count {
            let Some(name) = statement.parameter_name(index) else {
                return Err(Error::Invalid(
                    "a named parameter mapping cannot fill a positional placeholder".into(),
                ));
            };
            let key = parameter_key(name);
            let Some((_, value)) = arguments
                .named
                .iter()
                .find(|(candidate, _)| candidate == key || candidate == name)
            else {
                return Err(Error::Invalid(format!("missing named parameter: {name}")));
            };
            statement.raw_bind_parameter(index, value)?;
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
        statement.raw_bind_parameter(index + 1, value)?;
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
            last_insert_rowid: connection.last_insert_rowid(),
        })
    })
    .map_err(raw_error)
}

pub(crate) fn execute_many(
    connection: &mut Connection,
    sql: &str,
    arguments: &[SqlArguments],
) -> Result<SqlRows> {
    with_authorizer(connection, |connection| {
        let mut statement = connection.prepare(sql)?;
        if statement.column_count() != 0 {
            return Err(Error::Invalid(
                "executemany requires a statement that returns no rows".into(),
            ));
        }
        let mut changes = 0_u64;
        for arguments in arguments {
            bind(&mut statement, arguments)?;
            changes += statement.raw_execute()? as u64;
        }
        drop(statement);
        Ok(SqlRows {
            columns: Vec::new(),
            rows: Vec::new(),
            changes,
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
            last_insert_rowid: connection.last_insert_rowid(),
        })
    })
    .map_err(raw_error)
}

impl crate::Database {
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
        self.acquire(None, self.timeout, move |mut lease, wait| {
            wait.run(|| {
                let connection = lease.connection();
                crate::check_cancel(&wait.cancelled)?;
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
        let sql = sql.to_owned();
        self.acquire(None, self.timeout, move |mut lease, wait| {
            wait.run(|| {
                let connection = lease.connection();
                crate::check_cancel(&wait.cancelled)?;
                execute_many(connection, &sql, &arguments)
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
        self.acquire(None, self.timeout, move |mut lease, wait| {
            wait.run(|| {
                let connection = lease.connection();
                crate::check_cancel(&wait.cancelled)?;
                execute_script(connection, &script)
            })
        })
        .await
    }
}

impl crate::Session {
    /// Run one local SQL statement in this session's transaction.
    ///
    /// A root transaction and a nested scope both use the same SQLite
    /// transaction. A failed or cancelled statement leaves the owning context
    /// manager to roll the transaction back; it does not commit.
    pub async fn sql_execute(&self, sql: &str, arguments: SqlArguments) -> Result<SqlRows> {
        let sql = sql.to_owned();
        self.run(move |connection, cancelled| {
            crate::check_cancel(cancelled)?;
            execute(connection, &sql, &arguments)
        })
        .await
    }

    /// Run one local SQL statement once per argument set in this session.
    pub async fn sql_executemany(
        &self,
        sql: &str,
        arguments: Vec<SqlArguments>,
    ) -> Result<SqlRows> {
        let sql = sql.to_owned();
        self.run(move |connection, cancelled| {
            crate::check_cancel(cancelled)?;
            execute_many(connection, &sql, &arguments)
        })
        .await
    }

    /// Run a local SQL script in this session's transaction.
    pub async fn sql_executescript(&self, script: &str) -> Result<SqlRows> {
        let script = script.to_owned();
        self.run(move |connection, cancelled| {
            crate::check_cancel(cancelled)?;
            execute_script(connection, &script)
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
        for sql in ["BEGIN", "COMMIT", "ROLLBACK", "SAVEPOINT x", "ATTACH ':memory:' AS x"] {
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
