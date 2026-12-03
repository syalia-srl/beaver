use crate::{
    Database, Error, Result, Session, check_cancel,
    events::{self, AutoEvent},
    json::batch_entries,
    operation::Owner,
    security::{Credential, now},
};
use rusqlite::{Connection, params};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::sync::{Arc, atomic::AtomicBool};
use zeroize::Zeroizing;

#[derive(Clone)]
pub struct Dictionary {
    name: String,
    owner: Owner,
    credential: Option<Arc<Credential>>,
}

pub type SetEntry = (String, Value, Option<f64>);
pub type ItemPage = Vec<(String, Value)>;

#[derive(Clone, Copy)]
pub struct PageSize(u16);

impl PageSize {
    pub const DEFAULT: Self = Self(64);

    pub fn new(rows: u16) -> Result<Self> {
        if (1..=1024).contains(&rows) {
            Ok(Self(rows))
        } else {
            Err(Error::Invalid(
                "page size must be between 1 and 1024".into(),
            ))
        }
    }
}

pub struct ItemCursor {
    dictionary: Dictionary,
    size: PageSize,
    after: Option<String>,
    exhausted: bool,
}

impl ItemCursor {
    /// Sorted keyset scan. Outside a session each page sees a new snapshot.
    pub async fn next_page(&mut self) -> Result<ItemPage> {
        if self.exhausted {
            return Ok(Vec::new());
        }
        let page = self
            .dictionary
            .items_page(self.after.as_deref(), self.size)
            .await?;
        self.exhausted = page.len() < usize::from(self.size.0);
        if let Some((last, _)) = page.last() {
            self.after = Some(last.clone());
        }
        Ok(page)
    }
}

impl Database {
    pub fn dict(&self, name: &str) -> Dictionary {
        Dictionary::new(Owner::Database(self.clone()), name)
    }

    pub async fn encrypted_dict(&self, name: &str, secret: String) -> Result<Dictionary> {
        self.dict(name).with_secret(secret).await
    }
}

impl Session {
    pub fn dict(&self, name: &str) -> Dictionary {
        Dictionary::new(Owner::Session(self.borrowed()), name)
    }

    pub async fn encrypted_dict(&self, name: &str, secret: String) -> Result<Dictionary> {
        self.dict(name).with_secret(secret).await
    }

    /// Spike adapter for existing language builds. New callers should use Dictionary.
    pub async fn call(
        &self,
        op: String,
        name: String,
        key: String,
        value: Value,
        ttl: Option<f64>,
    ) -> Result<Value> {
        let dict = self.dict(&name);
        match op.as_str() {
            "set" => Ok(json!(dict.set(&key, value, ttl).await?)),
            "get" => dict.get(&key).await,
            "fetch" => dict.fetch(&key, value).await,
            "pop" => dict.pop(&key, value).await,
            "delete" => Ok(json!(dict.delete(&key).await?)),
            "clear" => Ok(json!(dict.clear().await?)),
            "contains" => Ok(json!(dict.contains(&key).await?)),
            "count" => Ok(json!(dict.count().await?)),
            "items" => Ok(json!(dict.items().await?)),
            "batch" => Ok(json!(
                dict.set_batch(batch_entries(serde_json::from_value(value)?))
                    .await?
            )),
            _ => Err(Error::Invalid(format!("unknown operation: {op}"))),
        }
    }
}

impl Dictionary {
    fn new(owner: Owner, name: &str) -> Self {
        Self {
            name: name.into(),
            owner,
            credential: None,
        }
    }

    async fn with_secret(mut self, secret: String) -> Result<Self> {
        let secret = Zeroizing::new(secret);
        validate_namespace(&self.name)?;
        let name = self.name.clone();
        // A writable open may initialize a plaintext namespace's metadata. A
        // read-only open only authenticates metadata that already exists; it
        // never creates or rewrites a credential row.
        let credential = if self.owner.database().read_only() {
            self.owner
                .operate(false, move |c, _| {
                    Credential::open_existing(c, &name, &secret)
                })
                .await?
        } else {
            self.owner
                .operate(true, move |c, _| Credential::open(c, &name, &secret))
                .await?
        };
        self.credential = Some(Arc::new(credential));
        Ok(self)
    }

    /// Whether this name belongs to the engine's reserved system rows.
    ///
    /// This mirrors 2.5's ``AsyncBeaverDict.is_system``. It is a predicate,
    /// not an exemption: every operation still goes through
    /// `validate_namespace` and stays refused.
    pub fn is_system(&self) -> bool {
        is_system_name(&self.name)
    }

    /// Reuse an authenticated dictionary inside a scope. Metadata is checked again.
    pub fn in_session(&self, session: &Session) -> Self {
        Self {
            owner: Owner::Session(session.borrowed()),
            ..self.clone()
        }
    }

    pub(crate) async fn operate<T: Send + 'static>(
        &self,
        write: bool,
        operation: impl FnOnce(&Connection, &str, Option<&Credential>, &AtomicBool) -> Result<T>
        + Send
        + 'static,
    ) -> Result<T> {
        validate_namespace(&self.name)?;
        let name = self.name.clone();
        let credential = self.credential.clone();
        let operation = move |c: &Connection, flag: &AtomicBool| {
            Credential::authorize(c, &name, credential.as_deref())?;
            operation(c, &name, credential.as_deref(), flag)
        };
        self.owner.operate(write, operation).await
    }

    /// One write that also appends the automatic events inside the same
    /// transaction, after the mutation and its credential check succeeded.
    async fn operate_notify<T: Send + 'static>(
        &self,
        coordinated: bool,
        notices: Vec<AutoEvent>,
        operation: impl FnOnce(&Connection, &str, Option<&Credential>, &AtomicBool) -> Result<T>
        + Send
        + 'static,
    ) -> Result<T> {
        validate_namespace(&self.name)?;
        let wake = !notices.is_empty();
        let name = self.name.clone();
        let credential = self.credential.clone();
        let operation = move |c: &Connection, flag: &AtomicBool| {
            Credential::authorize(c, &name, credential.as_deref())?;
            let value = operation(c, &name, credential.as_deref(), flag)?;
            for notice in &notices {
                events::write(c, Some(notice))?;
            }
            Ok(value)
        };
        if coordinated {
            let value =
                crate::lock::internal_write(&self.owner, "dict", &self.name, operation).await?;
            if wake {
                self.owner.database().channels().wake();
            }
            return Ok(value);
        }
        self.owner.operate_notifying(wake, operation).await
    }

    /// One streaming write whose events are built per item inside the same
    /// transaction. `load` cannot know the whole notice list up front without
    /// buffering the input, so it receives the topic instead.
    pub(crate) async fn operate_with_topic<T: Send + 'static>(
        &self,
        operation: impl FnOnce(
            &Connection,
            &str,
            Option<&Credential>,
            &AtomicBool,
            &events::Topic,
        ) -> Result<T>
        + Send
        + 'static,
    ) -> Result<T> {
        validate_namespace(&self.name)?;
        let topic = events::topic(&self.owner.database(), "dict", &self.name);
        let wake = topic.active();
        let name = self.name.clone();
        let credential = self.credential.clone();
        let operation = move |c: &Connection, flag: &AtomicBool| {
            Credential::authorize(c, &name, credential.as_deref())?;
            operation(c, &name, credential.as_deref(), flag, &topic)
        };
        self.owner.operate_notifying(wake, operation).await
    }

    pub async fn set(&self, key: &str, value: Value, ttl: Option<f64>) -> Result<()> {
        let key = key.to_owned();
        let topic = events::topic(&self.owner.database(), "dict", &self.name);
        let notices = topic
            .event("set", || Some(json!({"key": &key})))
            .into_iter()
            .collect();
        self.operate_notify(true, notices, move |c, name, credential, _| {
            set(c, name, credential, &key, &value, ttl)
        })
        .await
    }

    pub async fn set_typed<T: Serialize>(
        &self,
        key: &str,
        value: T,
        ttl: Option<f64>,
    ) -> Result<()> {
        self.set(key, to_json(value)?, ttl).await
    }

    /// For a top-level untyped value, use [Self::get]. For an untyped field
    /// inside a Serde type, use [crate::deserialize_json_value] as its
    /// `deserialize_with` hook to preserve all JSON property names.
    pub async fn get_typed<T: DeserializeOwned>(&self, key: &str) -> Result<T> {
        Ok(serde_json::from_value(self.get(key).await?)?)
    }

    async fn lookup(
        &self,
        key: &str,
        pop: bool,
        notice: Option<AutoEvent>,
        held: Option<crate::Lock>,
    ) -> Result<Option<Value>> {
        let lookup_key = key.to_owned();
        let name = self.name.clone();
        let credential = self.credential.clone();
        validate_namespace(&name)?;
        let operation = move |c: &Connection, _: &AtomicBool| {
            // The one-row seed keeps credential checks active even when the
            // requested key is absent. Both lookups use the same snapshot.
            let mut statement = c.prepare_cached(
                "SELECT security.key, security.value, item.key, item.value, item.expires_at
                 FROM (SELECT 1) AS seed
                 LEFT JOIN __beaver_dicts__ AS security
                   ON security.dict_name COLLATE BINARY='__security__'
                  AND security.key COLLATE BINARY=?1
                 LEFT JOIN __beaver_dicts__ AS item
                   ON item.dict_name COLLATE BINARY=?1 AND item.key COLLATE BINARY=?2",
            )?;
            let mut rows = statement.query(params![name, lookup_key])?;
            let row = rows.next()?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            let metadata: Option<String> =
                if row.get_ref(0)?.data_type() == rusqlite::types::Type::Null {
                    None
                } else {
                    Some(row.get(1)?)
                };
            Credential::authorize_metadata(metadata.as_deref(), credential.as_deref())?;
            if row.get_ref(2)?.data_type() == rusqlite::types::Type::Null {
                return Ok((None, None));
            }
            let raw: String = row.get(3)?;
            let expires: Option<f64> = row.get(4)?;
            drop(rows);
            drop(statement);
            let expired_at = expires.and_then(|expiry| {
                let cutoff = now();
                (expiry < cutoff).then_some(cutoff)
            });
            let value = if expired_at.is_some() {
                None
            } else {
                Some(Credential::decode(credential.as_deref(), &raw)?)
            };
            if pop {
                delete(c, &name, &lookup_key)?;
                // Expired rows are removed without emitting a delete event.
                if expired_at.is_none() {
                    events::write(c, notice.as_ref())?;
                }
            }
            Ok((value, expired_at.map(|cutoff| (raw, expires, cutoff))))
        };
        let (value, expired_at) = if pop {
            self.owner.operate(true, operation).await?
        } else {
            self.owner.read_statement(operation).await?
        };
        if let Some((raw, expiry, cutoff)) =
            expired_at.filter(|_| !pop && !self.owner.database().read_only())
        {
            let key = key.to_owned();
            let name = self.name.clone();
            let credential = self.credential.clone();
            let operation = move |c: &Connection, _: &AtomicBool| {
                Credential::authorize(c, &name, credential.as_deref())?;
                c.prepare_cached(
                    "DELETE FROM __beaver_dicts__ WHERE dict_name COLLATE BINARY=?
                     AND key COLLATE BINARY=? AND value COLLATE BINARY=? AND expires_at=? AND expires_at<?",
                )?
                .execute(params![name, key, raw, expiry, cutoff])?;
                Ok(())
            };
            if let Some(held) = held {
                // Python pop already holds the namespace lease while it
                // validates the model and deletes in its outer transaction.
                let name = format!("__internal_lock__dict__{}", self.name);
                self.owner
                    .operate(true, move |c, flag| {
                        held.check_internal_owner(c, &name)?;
                        operation(c, flag)
                    })
                    .await?;
            } else {
                crate::lock::internal_write(&self.owner, "dict", &self.name, operation).await?;
            }
        }
        Ok(value)
    }

    pub async fn get(&self, key: &str) -> Result<Value> {
        self.lookup(key, false, None, None)
            .await?
            .ok_or_else(|| Error::Missing(key.into()))
    }

    #[cfg(any(feature = "python", test))]
    pub(crate) async fn get_under_lock(&self, key: &str, lock: crate::Lock) -> Result<Value> {
        self.lookup(key, false, None, Some(lock))
            .await?
            .ok_or_else(|| Error::Missing(key.into()))
    }

    pub async fn fetch(&self, key: &str, default: Value) -> Result<Value> {
        Ok(self
            .lookup(key, false, None, None)
            .await?
            .unwrap_or(default))
    }

    pub async fn pop(&self, key: &str, default: Value) -> Result<Value> {
        let topic = events::topic(&self.owner.database(), "dict", &self.name);
        let notice = topic.event("del", || Some(json!({"key": key})));
        let active = notice.is_some();
        let value = self.lookup(key, true, notice, None).await?;
        if active && value.is_some() {
            self.owner.database().channels().wake();
        }
        Ok(value.unwrap_or(default))
    }

    pub async fn delete(&self, key: &str) -> Result<()> {
        let key = key.to_owned();
        let topic = events::topic(&self.owner.database(), "dict", &self.name);
        let notices = topic
            .event("del", || Some(json!({"key": &key})))
            .into_iter()
            .collect();
        self.operate_notify(false, notices, move |c, name, _, _| delete(c, name, &key))
            .await
    }

    pub async fn clear(&self) -> Result<()> {
        let topic = events::topic(&self.owner.database(), "dict", &self.name);
        let notices = topic
            .event("clear", || Some(json!({})))
            .into_iter()
            .collect();
        self.operate_notify(false, notices, |c, name, _, _| clear(c, name))
            .await
    }

    pub async fn contains(&self, key: &str) -> Result<bool> {
        let key = key.to_owned();
        self.operate(false, move |c, name, _, _| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM __beaver_dicts__ WHERE dict_name COLLATE BINARY=? AND key COLLATE BINARY=?)",
                params![name, key],
                |row| row.get(0),
            )?)
        })
        .await
    }

    pub async fn count(&self) -> Result<u64> {
        self.operate(false, |c, name, _, _| count(c, name)).await
    }

    pub async fn set_batch(&self, entries: Vec<SetEntry>) -> Result<()> {
        self.operate(true, move |c, name, credential, flag| {
            write_batch(c, name, credential, flag, entries)
        })
        .await
    }

    #[cfg(feature = "python")]
    pub(crate) async fn try_unleased_batch(&self, entries: Vec<SetEntry>) -> Result<bool> {
        validate_namespace(&self.name)?;
        let name = self.name.clone();
        let credential = self.credential.clone();
        crate::lock::internal_try_write(&self.owner, "dict", &self.name, move |c, flag| {
            Credential::authorize(c, &name, credential.as_deref())?;
            write_batch(c, &name, credential.as_deref(), flag, entries)
        })
        .await
    }

    pub async fn items_page(&self, after: Option<&str>, size: PageSize) -> Result<ItemPage> {
        let after = after.map(str::to_owned);
        self.operate(false, move |c, name, credential, flag| {
            let mut result = Vec::with_capacity(usize::from(size.0));
            scan(
                c,
                name,
                credential,
                after.as_deref(),
                i64::from(size.0),
                flag,
                |key, value| {
                    result.push((key, value));
                    Ok(())
                },
            )?;
            Ok(result)
        })
        .await
    }

    pub fn items_cursor(&self, size: PageSize) -> ItemCursor {
        ItemCursor {
            dictionary: self.clone(),
            size,
            after: None,
            exhausted: false,
        }
    }

    /// Compatibility method for small collections. Use items_cursor for bounded scans.
    pub async fn items(&self) -> Result<ItemPage> {
        self.operate(false, |c, name, credential, flag| {
            let mut result = Vec::new();
            scan(c, name, credential, None, -1, flag, |key, value| {
                result.push((key, value));
                Ok(())
            })?;
            Ok(result)
        })
        .await
    }

    pub async fn keys_page(&self, after: Option<&str>, size: PageSize) -> Result<Vec<String>> {
        self.scan_keys(after, i64::from(size.0)).await
    }

    pub async fn keys(&self) -> Result<Vec<String>> {
        self.scan_keys(None, -1).await
    }

    async fn scan_keys(&self, after: Option<&str>, limit: i64) -> Result<Vec<String>> {
        let after = after.map(str::to_owned);
        self.operate(false, move |c, name, _, flag| {
            let mut statement = c.prepare_cached(if after.is_some() {
                "SELECT key FROM __beaver_dicts__
                 WHERE dict_name COLLATE BINARY=?1 AND key COLLATE BINARY>?2
                 ORDER BY key COLLATE BINARY LIMIT ?3"
            } else {
                "SELECT key FROM __beaver_dicts__ WHERE dict_name COLLATE BINARY=?1
                 ORDER BY key COLLATE BINARY LIMIT ?3"
            })?;
            let mut result = Vec::new();
            let mut rows = statement.query(params![name, after, limit])?;
            while let Some(row) = rows.next()? {
                check_cancel(flag)?;
                result.push(row.get(0)?);
            }
            Ok(result)
        })
        .await
    }

    pub async fn values(&self) -> Result<Vec<Value>> {
        Ok(self
            .items()
            .await?
            .into_iter()
            .map(|(_, value)| value)
            .collect())
    }
}

/// The names 2.5 reports from ``AsyncBeaverDict.is_system``.
///
/// These three rows belong to the engine itself. The predicate lives here so
/// the Python compatibility shim reads one list instead of keeping a second
/// copy, and `validate_namespace` uses the same list to keep the rows
/// protected on every operation.
pub fn is_system_name(name: &str) -> bool {
    matches!(
        name,
        "__metadata__" | "__security__" | "__beaver_event_registry__"
    )
}

fn validate_namespace(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::Invalid("dictionary name must be nonempty".into()));
    }
    if is_system_name(name) {
        return Err(Error::ReservedNamespace(name.into()));
    }
    Ok(())
}

// JSON has no nonfinite values. Serde JSON normalizes nonfinite floats to null.
fn to_json<T: Serialize>(value: T) -> Result<Value> {
    Ok(crate::parse_json(&serde_json::to_string(&value)?)?)
}

fn write_batch(
    c: &Connection,
    name: &str,
    credential: Option<&Credential>,
    flag: &AtomicBool,
    entries: Vec<SetEntry>,
) -> Result<()> {
    for (key, value, ttl) in entries {
        check_cancel(flag)?;
        set(c, name, credential, &key, &value, ttl)?;
    }
    Ok(())
}

pub(crate) fn set(
    c: &Connection,
    name: &str,
    credential: Option<&Credential>,
    key: &str,
    value: &Value,
    ttl: Option<f64>,
) -> Result<()> {
    let expiry = ttl
        .map(|ttl| {
            let expiry = now() + ttl;
            if ttl > 0. && expiry.is_finite() {
                Ok(expiry)
            } else {
                Err(Error::InvalidTtl)
            }
        })
        .transpose()?;
    const UPSERT: &str =
        "INSERT INTO __beaver_dicts__ (dict_name,key,value,expires_at) VALUES (?,?,?,?)
         ON CONFLICT(dict_name COLLATE BINARY,key COLLATE BINARY) DO UPDATE
         SET value=excluded.value, expires_at=excluded.expires_at";
    let raw = Credential::encode(credential, value)?;
    c.prepare_cached(UPSERT)?
        .execute(params![name, key, raw, expiry])?;
    Ok(())
}

fn delete(c: &Connection, name: &str, key: &str) -> Result<()> {
    if c.execute(
        "DELETE FROM __beaver_dicts__ WHERE dict_name COLLATE BINARY=? AND key COLLATE BINARY=?",
        params![name, key],
    )? == 0
    {
        return Err(Error::Missing(key.into()));
    }
    Ok(())
}

pub(crate) fn clear(c: &Connection, name: &str) -> Result<()> {
    c.execute(
        "DELETE FROM __beaver_dicts__ WHERE dict_name COLLATE BINARY=?",
        [name],
    )?;
    Ok(())
}

pub(crate) fn count(c: &Connection, name: &str) -> Result<u64> {
    let count: i64 = c.query_row(
        "SELECT count(*) FROM __beaver_dicts__ WHERE dict_name COLLATE BINARY=?",
        [name],
        |row| row.get(0),
    )?;
    Ok(count as u64)
}

pub(crate) fn scan(
    c: &Connection,
    name: &str,
    credential: Option<&Credential>,
    after: Option<&str>,
    limit: i64,
    flag: &AtomicBool,
    mut visit: impl FnMut(String, Value) -> Result<()>,
) -> Result<()> {
    let mut statement = c.prepare_cached(if after.is_some() {
        "SELECT key,value FROM __beaver_dicts__ WHERE dict_name COLLATE BINARY=?1 AND key COLLATE BINARY>?2 ORDER BY key COLLATE BINARY LIMIT ?3"
    } else {
        "SELECT key,value FROM __beaver_dicts__ WHERE dict_name COLLATE BINARY=?1 ORDER BY key COLLATE BINARY LIMIT ?3"
    })?;
    let mut rows = statement.query(params![name, after, limit])?;
    while let Some(row) = rows.next()? {
        check_cancel(flag)?;
        visit(
            row.get(0)?,
            Credential::decode(credential, &row.get::<_, String>(1)?)?,
        )?;
    }
    Ok(())
}
