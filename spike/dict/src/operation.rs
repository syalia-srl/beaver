use crate::{Database, Error, Result, Session, check_cancel};
use rusqlite::Connection;
use std::sync::atomic::AtomicBool;

#[derive(Clone)]
pub(crate) enum Owner {
    Database(Database),
    Session(Session),
}

impl Owner {
    /// The database that owns this handle. Cloning is cheap (the connection
    /// and hub are shared), and automatic events need the hub to check whether
    /// the topic's bus was opened in this process.
    pub(crate) fn database(&self) -> Database {
        match self {
            Owner::Database(db) => db.clone(),
            Owner::Session(session) => session.database(),
        }
    }

    pub(crate) async fn session(&self, write: bool) -> Result<Session> {
        match self {
            Owner::Database(db) => db.session(write.then_some(true)).await,
            Owner::Session(session) => Ok(session.clone()),
        }
    }

    /// Whether the owner is a transaction-scoped session with an open
    /// transaction. A database handle is never in one between operations.
    pub(crate) async fn in_transaction(&self) -> Result<bool> {
        match self {
            Owner::Database(_) => Ok(false),
            Owner::Session(session) => session.in_transaction().await,
        }
    }

    pub(crate) async fn operate<T: Send + 'static>(
        &self,
        write: bool,
        operation: impl FnOnce(&Connection, &AtomicBool) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        // A read-only session can still be handed a write by a manager. Catch
        // it here so the error is beaver's, not SQLite's deferred rejection.
        if write && self.database().read_only() {
            return Err(Error::ReadOnly);
        }
        let write_cursors = self.database().write_cursors;
        #[cfg(not(target_arch = "wasm32"))]
        if let Owner::Database(db) = self {
            return db
                .operate(write, move |c, flag| {
                    if write {
                        return operation(c, flag);
                    }
                    // Keep all reads in the operation in the same snapshot.
                    write_cursors.finish_statements(c, flag)?;
                    let snapshot = c.savepoint()?;
                    let result = operation(&snapshot, flag)?;
                    check_cancel(flag)?;
                    snapshot.commit()?;
                    Ok(result)
                })
                .await;
        }
        let session = self.session(write).await?;
        let result = session
            .run(move |c, flag| {
                write_cursors.finish_statements(c, flag)?;
                let savepoint = c.savepoint()?;
                #[cfg(not(target_arch = "wasm32"))]
                if write {
                    reserve_write(&savepoint)?;
                }
                let result = operation(&savepoint, flag)?;
                check_cancel(flag)?;
                savepoint.commit()?;
                Ok(result)
            })
            .await?;
        if write && matches!(self, Owner::Database(_)) {
            session.finish(true).await?;
        }
        Ok(result)
    }

    /// One statement supplies its own snapshot. An owning session already
    /// provides the snapshot, so keep its normal operation and lease rules.
    pub(crate) async fn read_statement<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Connection, &AtomicBool) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Owner::Database(db) = self {
            let write_cursors = db.write_cursors.clone();
            return db
                .operate(false, move |c, flag| {
                    write_cursors.finish_statements(c, flag)?;
                    let value = operation(c, flag)?;
                    check_cancel(flag)?;
                    Ok(value)
                })
                .await;
        }
        self.operate(false, operation).await
    }

    /// Run one write and wake same-process subscribers afterwards. The event
    /// rows themselves are written by the closure, inside the transaction, so
    /// no callback can run while the SQLite lock is held.
    pub(crate) async fn operate_notifying<T: Send + 'static>(
        &self,
        wake: bool,
        operation: impl FnOnce(&Connection, &AtomicBool) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let result = self.operate(true, operation).await?;
        if wake {
            self.database().channels().wake();
        }
        Ok(result)
    }

    pub(crate) async fn internal_write_notify<T: Send + 'static>(
        &self,
        kind: &str,
        namespace: &str,
        notices: Vec<crate::events::AutoEvent>,
        operation: impl FnOnce(&Connection, &AtomicBool) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let wake = !notices.is_empty();
        let value = crate::lock::internal_write(self, kind, namespace, move |c, flag| {
            let value = operation(c, flag)?;
            for notice in &notices {
                crate::events::write(c, Some(notice))?;
            }
            Ok(value)
        })
        .await?;
        if wake {
            self.database().channels().wake();
        }
        Ok(value)
    }

    /// Run one write and append its automatic events in the same transaction.
    /// Each event is best effort (an event-only savepoint); the mutation is
    /// not rolled back because a notification could not be written.
    pub(crate) async fn operate_notify<T: Send + 'static>(
        &self,
        notices: Vec<crate::events::AutoEvent>,
        operation: impl FnOnce(&Connection, &AtomicBool) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let wake = !notices.is_empty();
        self.operate_notifying(wake, move |c, flag| {
            let value = operation(c, flag)?;
            for notice in &notices {
                crate::events::write(c, Some(notice))?;
            }
            Ok(value)
        })
        .await
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn reserve_write(c: &Connection) -> Result<()> {
    use rusqlite::TransactionState;

    let state = c.transaction_state(Some("main"))?;
    if state == TransactionState::Write {
        return Ok(());
    }
    // Acquire the writer before reading data. This opens a
    // SQLite write transaction even though the statement changes no rows.
    let mut statement = c.prepare_cached("UPDATE __beaver_dicts__ SET value=value WHERE 0")?;
    let mut attempt = 0;
    loop {
        match statement.execute([]).map_err(Error::from) {
            Err(Error::LockTimeout) if state == TransactionState::Read => {
                if attempt == 0 {
                    let mode: String =
                        c.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
                    if mode != "wal" {
                        // A rollback-journal writer may need this reader to
                        // release its lock before it can commit.
                        return Err(Error::SnapshotConflict);
                    }
                }
                // SQLite bypasses the busy handler on promotion. In WAL a
                // writer can finish while we retain our snapshot. If it
                // committed changes, SQLite will return BUSY_SNAPSHOT.
                if !crate::sqlite_busy(attempt) {
                    return Err(Error::LockTimeout);
                }
                attempt = (attempt + 1).min(9);
            }
            result => return result.map(|_| ()),
        }
    }
}
