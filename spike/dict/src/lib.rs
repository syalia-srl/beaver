//! Dictionary-only migration experiment. Each session exclusively owns its connection.
use async_lock::{Mutex as AsyncMutex, MutexGuardArc};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("missing key: {0}")]
    Missing(String),
    #[error("{0}")]
    Invalid(String),
}
type Result<T> = std::result::Result<T, Error>;

#[cfg(not(target_arch = "wasm32"))]
async fn work<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Invalid(e.to_string()))?
}
#[cfg(target_arch = "wasm32")]
async fn work<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    f()
}

#[derive(Clone)]
pub struct Database(Arc<AsyncMutex<Connection>>);

impl Database {
    pub async fn open(path: String) -> Result<Self> {
        let connection = work(move || {
            let c = Connection::open(path)?;
            c.execute_batch(
                "CREATE TABLE IF NOT EXISTS __beaver_dicts__(
                dict_name TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
                expires_at REAL, PRIMARY KEY(dict_name,key))",
            )?;
            Ok(c)
        })
        .await?;
        Ok(Self(Arc::new(AsyncMutex::new(connection))))
    }
    /// None is one autocommit operation. Some(write) opens an explicit transaction.
    pub async fn session(&self, write: Option<bool>) -> Result<Session> {
        let guard = self.0.lock_arc().await;
        work(move || {
            if let Some(write) = write {
                guard.execute_batch(if write {
                    "BEGIN IMMEDIATE"
                } else {
                    "BEGIN DEFERRED"
                })?;
            }
            Ok(Session(Arc::new(Mutex::new(Some(Lease {
                guard,
                transaction: write.is_some(),
            })))))
        })
        .await
    }
}

struct Lease {
    guard: MutexGuardArc<Connection>,
    transaction: bool,
}
impl Drop for Lease {
    fn drop(&mut self) {
        if self.transaction && !self.guard.is_autocommit() {
            let _ = self.guard.execute_batch("ROLLBACK");
        }
    }
}
#[derive(Clone)]
pub struct Session(Arc<Mutex<Option<Lease>>>);

impl Session {
    pub async fn finish(&self, commit: bool) -> Result<()> {
        let inner = self.0.clone();
        work(move || {
            let lease = inner.lock().unwrap().take().ok_or_else(closed)?;
            if lease.transaction {
                lease
                    .guard
                    .execute_batch(if commit { "COMMIT" } else { "ROLLBACK" })?;
            }
            Ok(())
        })
        .await
    }
    pub async fn call(
        &self,
        op: String,
        name: String,
        key: String,
        value: Value,
        ttl: Option<f64>,
    ) -> Result<Value> {
        let inner = self.0.clone();
        work(move || {
            let lock = inner.lock().unwrap();
            let c = &lock.as_ref().ok_or_else(closed)?.guard;
            execute(c, &op, &name, &key, value, ttl)
        })
        .await
    }
}
fn closed() -> Error {
    Error::Invalid("session closed".into())
}

fn execute(
    c: &Connection,
    op: &str,
    name: &str,
    key: &str,
    value: Value,
    ttl: Option<f64>,
) -> Result<Value> {
    let id = params![name, key];
    match op {
        "batch" => {
            let entries: Vec<(String, Value, Option<f64>)> = serde_json::from_value(value)?;
            c.execute_batch("SAVEPOINT beaver_dict_batch")?;
            for (key, value, ttl) in entries {
                if let Err(error) = execute(c, "set", name, &key, value, ttl) {
                    c.execute_batch("ROLLBACK TO beaver_dict_batch; RELEASE beaver_dict_batch")?;
                    return Err(error);
                }
            }
            c.execute_batch("RELEASE beaver_dict_batch")?;
        }
        "set" => {
            if ttl.is_some_and(|x| !x.is_finite() || x <= 0.) {
                return Err(Error::Invalid("ttl_seconds must be positive".into()));
            }
            c.execute("INSERT OR REPLACE INTO __beaver_dicts__ VALUES(?1,?2,?3,(julianday('now')-2440587.5)*86400+?4)",params![name,key,value.to_string(),ttl])?;
        }
        "delete" => {
            if c.execute(
                "DELETE FROM __beaver_dicts__ WHERE dict_name=? AND key=?",
                id,
            )? == 0
            {
                return Err(Error::Missing(key.into()));
            }
        }
        "clear" => {
            c.execute("DELETE FROM __beaver_dicts__ WHERE dict_name=?", [name])?;
        }
        "get" | "fetch" | "pop" => {
            let sql = if op == "pop" {
                "DELETE FROM __beaver_dicts__ WHERE dict_name=? AND key=? RETURNING value, expires_at IS NULL OR expires_at>(julianday('now')-2440587.5)*86400"
            } else {
                "SELECT value, expires_at IS NULL OR expires_at>(julianday('now')-2440587.5)*86400 FROM __beaver_dicts__ WHERE dict_name=? AND key=?"
            };
            let row = c
                .query_row(sql, id, |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))
                })
                .optional()?;
            if let Some((raw, true)) = row {
                return Ok(serde_json::from_str(&raw)?);
            }
            if row.is_some() && op != "pop" {
                c.execute("DELETE FROM __beaver_dicts__ WHERE dict_name=? AND key=? AND expires_at<=(julianday('now')-2440587.5)*86400",id)?;
            }
            return if op == "get" {
                Err(Error::Missing(key.into()))
            } else {
                Ok(value)
            };
        }
        "count" => {
            return Ok(json!(c.query_row(
                "SELECT count(*) FROM __beaver_dicts__ WHERE dict_name=?",
                [name],
                |r| r.get::<_, i64>(0)
            )?));
        }
        "contains" => {
            return Ok(json!(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM __beaver_dicts__ WHERE dict_name=? AND key=?)",
                id,
                |r| r.get::<_, bool>(0)
            )?));
        }
        "items" => {
            let mut stmt =
                c.prepare("SELECT key,value FROM __beaver_dicts__ WHERE dict_name=? ORDER BY key")?;
            let mut rows = stmt.query([name])?;
            let mut items = Vec::new();
            while let Some(row) = rows.next()? {
                items.push(json!([
                    row.get::<_, String>(0)?,
                    serde_json::from_str::<Value>(&row.get::<_, String>(1)?)?
                ]));
            }
            return Ok(Value::Array(items));
        }
        _ => return Err(Error::Invalid(format!("unknown operation: {op}"))),
    }
    Ok(Value::Null)
}
#[cfg(feature = "python")]
mod python;
#[cfg(target_arch = "wasm32")]
mod web;

/// Native Rust facade. Bindings use the same session dispatcher.
pub struct Dictionary<'a> {
    name: &'a str,
    owner: Owner<'a>,
}
enum Owner<'a> {
    Database(&'a Database),
    Session(&'a Session),
}
impl Database {
    pub fn dict<'a>(&'a self, name: &'a str) -> Dictionary<'a> {
        Dictionary {
            name,
            owner: Owner::Database(self),
        }
    }
    pub async fn transaction(&self) -> Result<Session> {
        self.session(Some(true)).await
    }
}
impl Session {
    pub fn dict<'a>(&'a self, name: &'a str) -> Dictionary<'a> {
        Dictionary {
            name,
            owner: Owner::Session(self),
        }
    }
}
impl Dictionary<'_> {
    async fn run(&self, op: &str, key: &str, value: Value, ttl: Option<f64>) -> Result<Value> {
        let session = match self.owner {
            Owner::Database(db) => db.session(None).await?,
            Owner::Session(tx) => tx.clone(),
        };
        session
            .call(op.into(), self.name.into(), key.into(), value, ttl)
            .await
    }
    pub async fn set(&self, key: &str, value: Value, ttl: Option<f64>) -> Result<()> {
        self.run("set", key, value, ttl).await?;
        Ok(())
    }
    pub async fn get(&self, key: &str) -> Result<Value> {
        self.run("get", key, Value::Null, None).await
    }
    pub async fn fetch(&self, key: &str, default: Value) -> Result<Value> {
        self.run("fetch", key, default, None).await
    }
    pub async fn pop(&self, key: &str, default: Value) -> Result<Value> {
        self.run("pop", key, default, None).await
    }
    pub async fn delete(&self, key: &str) -> Result<()> {
        self.run("delete", key, Value::Null, None).await?;
        Ok(())
    }
    pub async fn clear(&self) -> Result<()> {
        self.run("clear", "", Value::Null, None).await?;
        Ok(())
    }
    pub async fn contains(&self, key: &str) -> Result<bool> {
        Ok(self
            .run("contains", key, Value::Null, None)
            .await?
            .as_bool()
            .unwrap())
    }
    pub async fn count(&self) -> Result<u64> {
        Ok(self
            .run("count", "", Value::Null, None)
            .await?
            .as_u64()
            .unwrap())
    }
    pub async fn set_batch(&self, entries: Vec<(String, Value, Option<f64>)>) -> Result<()> {
        self.run("batch", "", serde_json::to_value(entries)?, None)
            .await?;
        Ok(())
    }
    pub async fn keys(&self) -> Result<Vec<String>> {
        Ok(self
            .items()
            .await?
            .into_iter()
            .map(|(key, _)| key)
            .collect())
    }
    pub async fn values(&self) -> Result<Vec<Value>> {
        Ok(self
            .items()
            .await?
            .into_iter()
            .map(|(_, value)| value)
            .collect())
    }
    pub async fn items(&self) -> Result<Vec<(String, Value)>> {
        Ok(serde_json::from_value(
            self.run("items", "", Value::Null, None).await?,
        )?)
    }
}
