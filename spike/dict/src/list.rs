use crate::{
    Database, Error, Format, LoadStrategy, Result, Session, StagedOutput, check_cancel,
    events::{self, AutoEvent},
    format::{publish, read_items},
    fracdex::between,
    json::{ListJsonValue, validate_list_depth},
    operation::Owner,
    parse_list_json,
};
use rusqlite::{Connection, OptionalExtension, Statement, params};
use serde_json::{Value, json};
use std::{
    io::{BufRead, Write},
    sync::atomic::AtomicBool,
};

/// An ordered, named collection of portable JSON values.
#[derive(Clone)]
pub struct List {
    name: String,
    owner: Owner,
}

/// Half-open slice bounds. Only a step of one is supported.
#[derive(Clone, Copy, Debug)]
pub struct ListSlice {
    pub start: Option<i64>,
    pub stop: Option<i64>,
    pub step: i64,
}

impl Default for ListSlice {
    fn default() -> Self {
        Self {
            start: None,
            stop: None,
            step: 1,
        }
    }
}

/// An owned batch. Dropping it without committing discards its pending writes.
pub struct ListBatch {
    list: List,
    pushes: Vec<Value>,
    prepends: Vec<Value>,
}

impl ListBatch {
    pub fn push(&mut self, value: Value) {
        self.pushes.push(value);
    }

    pub fn prepend(&mut self, value: Value) {
        self.prepends.push(value);
    }

    pub async fn commit(self) -> Result<()> {
        let Self {
            list,
            pushes,
            prepends,
        } = self;
        list.write_batch(pushes, prepends).await
    }
}

impl Database {
    pub fn list(&self, name: &str) -> List {
        List {
            name: name.into(),
            owner: Owner::Database(self.clone()),
        }
    }
}

impl Session {
    pub fn list(&self, name: &str) -> List {
        List {
            name: name.into(),
            owner: Owner::Session(self.borrowed()),
        }
    }
}

const INSERT: &str =
    "INSERT OR ABORT INTO __beaver_lists__(list_name,item_order,item_value) VALUES (?,?,?)";

impl List {
    async fn operate<T: Send + 'static>(
        &self,
        write: bool,
        operation: impl FnOnce(&Connection, &str, &AtomicBool) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let name = self.name.clone();
        self.owner
            .operate(write, move |c, flag| operation(c, &name, flag))
            .await
    }

    async fn operate_notify<T: Send + 'static>(
        &self,
        notices: Vec<AutoEvent>,
        operation: impl FnOnce(&Connection, &str, &AtomicBool) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let name = self.name.clone();
        self.owner
            .operate_notify(notices, move |c, flag| operation(c, &name, flag))
            .await
    }

    fn topic(&self) -> events::Topic {
        events::topic(&self.owner.database(), "list", &self.name)
    }

    pub async fn count(&self) -> Result<u64> {
        self.operate(false, |c, name, _| Ok(count(c, name)? as u64))
            .await
    }

    pub async fn get(&self, index: i64) -> Result<Value> {
        self.operate(false, move |c, name, _| {
            let (_, raw) = indexed(c, name, index)?;
            Ok(parse_list_json(&raw)?)
        })
        .await
    }

    pub async fn get_slice(&self, slice: ListSlice) -> Result<Vec<Value>> {
        if slice.step != 1 {
            return Err(Error::Invalid("list slice step must be one".into()));
        }
        self.operate(false, move |c, name, flag| {
            let len = count(c, name)?;
            let start = normalize(slice.start.unwrap_or(0), len).clamp(0, len);
            let stop = normalize(slice.stop.unwrap_or(len), len).clamp(0, len);
            let mut values = Vec::new();
            scan(c, name, (start, (stop - start).max(0)), flag, |value| {
                values.push(value);
                Ok(true)
            })?;
            Ok(values)
        })
        .await
    }

    /// Return an owned iterator over one snapshot, without retaining a connection.
    pub async fn iter(&self) -> Result<std::vec::IntoIter<Value>> {
        Ok(self.get_slice(ListSlice::default()).await?.into_iter())
    }

    pub async fn set(&self, index: i64, value: Value) -> Result<()> {
        let notices = self
            .topic()
            .event("set", || Some(json!({"index": index})))
            .into_iter()
            .collect();
        self.operate_notify(notices, move |c, name, _| {
            let (key, _) = indexed(c, name, index)?;
            c.execute(
                "UPDATE OR ABORT __beaver_lists__ SET item_value=? WHERE list_name COLLATE BINARY=? AND item_order COLLATE BINARY=?",
                params![encode(&value)?, name, key],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn delete(&self, index: i64) -> Result<()> {
        let notices = self
            .topic()
            .event("del", || Some(json!({"index": index})))
            .into_iter()
            .collect();
        self.operate_notify(notices, move |c, name, _| {
            let (key, _) = indexed(c, name, index)?;
            delete(c, name, &key)
        })
        .await
    }

    pub async fn contains(&self, needle: Value) -> Result<bool> {
        self.operate(false, move |c, name, flag| {
            let mut found = false;
            scan(c, name, (0, -1), flag, |value| {
                found = value == needle;
                Ok(!found)
            })?;
            Ok(found)
        })
        .await
    }

    pub async fn push(&self, value: Value) -> Result<()> {
        let notices = self.topic().event("push", || Some(json!({}))).into_iter().collect();
        self.write_end(vec![value], vec![], notices).await
    }

    pub async fn prepend(&self, value: Value) -> Result<()> {
        let notices = self
            .topic()
            .event("prepend", || Some(json!({})))
            .into_iter()
            .collect();
        self.write_end(vec![], vec![value], notices).await
    }

    pub async fn insert(&self, index: i64, value: Value) -> Result<()> {
        let topic = self.topic();
        let active = topic.active();
        // 2.5's insert delegating to prepend()/push() emitted that event too,
        // and its own insert event afterwards. Both writes share this
        // transaction, so a rollback removes both.
        let prepend = topic.event("prepend", || Some(json!({})));
        let push = topic.event("push", || Some(json!({})));
        let insert_event = topic.event("insert", || Some(json!({"index": index})));
        let name = self.name.clone();
        self.owner
            .operate_notifying(active, move |c, flag| {
                let len = count(c, &name)?;
                let offset = index.clamp(0, len);
                let left = row_at(c, &name, offset - 1)?.map(|(key, _)| key);
                let right = row_at(c, &name, offset)?.map(|(key, _)| key);
                let key = between(left.as_deref(), right.as_deref())?;
                let mut statement = c.prepare_cached(INSERT)?;
                insert(&mut statement, &name, &key, &value)?;
                if index <= 0 {
                    events::write(c, prepend.as_ref())?;
                } else if index >= len {
                    events::write(c, push.as_ref())?;
                }
                events::write(c, insert_event.as_ref())?;
                check_cancel(flag)
            })
            .await
    }

    pub async fn pop(&self) -> Result<Option<Value>> {
        let notices = self.topic().event("pop", || Some(json!({}))).into_iter().collect();
        self.remove_end(true, notices).await
    }

    pub async fn deque(&self) -> Result<Option<Value>> {
        let notices = self.topic().event("deque", || Some(json!({}))).into_iter().collect();
        self.remove_end(false, notices).await
    }

    async fn remove_end(&self, tail: bool, notices: Vec<AutoEvent>) -> Result<Option<Value>> {
        self.operate_notify(notices, move |c, name, _| {
            let sql = if tail {
                "SELECT item_order,item_value FROM __beaver_lists__ WHERE list_name COLLATE BINARY=? ORDER BY item_order COLLATE BINARY DESC LIMIT 1"
            } else {
                "SELECT item_order,item_value FROM __beaver_lists__ WHERE list_name COLLATE BINARY=? ORDER BY item_order COLLATE BINARY LIMIT 1"
            };
            let Some((key, raw)) = c.query_row(sql, [name], read_row).optional()? else {
                return Ok(None);
            };
            let value = parse_list_json(&raw)?;
            delete(c, name, &key)?;
            Ok(Some(value))
        }).await
    }

    pub async fn clear(&self) -> Result<()> {
        let notices = self.topic().event("clear", || Some(json!({}))).into_iter().collect();
        self.operate_notify(notices, |c, name, _| clear(c, name))
            .await
    }

    pub fn batched(&self) -> ListBatch {
        ListBatch {
            list: self.clone(),
            pushes: Vec::new(),
            prepends: Vec::new(),
        }
    }

    /// Apply both groups atomically. The most recent prepend becomes the head.
    pub async fn write_batch(&self, pushes: Vec<Value>, prepends: Vec<Value>) -> Result<()> {
        self.write_end(pushes, prepends, Vec::new()).await
    }

    /// The shared body of push, prepend and the batch. 2.5's batch scopes ran
    /// raw SQL and emitted nothing, so only the single-item entry points pass
    /// notices here.
    async fn write_end(
        &self,
        pushes: Vec<Value>,
        prepends: Vec<Value>,
        notices: Vec<AutoEvent>,
    ) -> Result<()> {
        if pushes.is_empty() && prepends.is_empty() {
            return Ok(());
        }
        let name = self.name.clone();
        self.owner
            .internal_write_notify("list", &self.name, notices, move |c, flag| {
                let mut append = EndWriter::new(c, &name, true)?;
                for value in pushes {
                    append.write(value, flag)?;
                }
                let mut prepend = EndWriter::new(c, &name, false)?;
                for value in prepends {
                    prepend.write(value, flag)?;
                }
                Ok(())
            })
            .await
    }

    /// Write and flush a single snapshot to an owned sink.
    pub async fn dump<W: Write + Send + 'static>(
        &self,
        format: Format,
        mut output: W,
    ) -> Result<W> {
        self.operate(false, move |c, name, flag| {
            if format == Format::Json {
                let date: String = c.query_row(
                    "SELECT strftime('%Y-%m-%dT%H:%M:%f+00:00','now')",
                    [],
                    |row| row.get(0),
                )?;
                output.write_all(b"{\"metadata\":")?;
                serde_json::to_writer(
                    &mut output,
                    &json!({
                        "type": "List", "name": name, "count": count(c, name)?, "dump_date": date,
                    }),
                )?;
                output.write_all(b",\"items\":[")?;
            }
            let mut first = true;
            scan(c, name, (0, -1), flag, |value| {
                if format == Format::Json && !first {
                    output.write_all(b",")?;
                }
                first = false;
                serde_json::to_writer(&mut output, &value)?;
                if format == Format::JsonLines {
                    output.write_all(b"\n")?;
                }
                Ok(true)
            })?;
            if format == Format::Json {
                output.write_all(b"]}")?;
            }
            output.flush()?;
            Ok(output)
        })
        .await
    }

    pub async fn dump_staged<S: StagedOutput + Send + 'static>(
        &self,
        format: Format,
        output: S,
    ) -> Result<S::Published>
    where
        S::Published: Send + 'static,
    {
        publish(self.dump(format, output).await?).await
    }

    /// Atomically replace a native destination with a complete dump.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn dump_file(&self, format: Format, path: std::path::PathBuf) -> Result<()> {
        self.dump_staged(format, crate::format::file_output(path).await?)
            .await
    }

    /// Stream a dump through one write scope. Invalid input rolls back the entire load.
    /// 2.5 called the decorated `clear` and `push` per item, so a successful
    /// overwrite publishes `clear` then one `push` per entry, all in this
    /// transaction; a rejected load publishes none.
    pub async fn load<R: BufRead + Send + 'static>(
        &self,
        format: Format,
        strategy: LoadStrategy,
        input: R,
    ) -> Result<()> {
        let topic = self.topic();
        let wake = topic.active();
        let name = self.name.clone();
        self.owner
            .operate_notifying(wake, move |c, flag| {
                if strategy == LoadStrategy::Overwrite {
                    clear(c, &name)?;
                    events::write(c, topic.event("clear", || Some(json!({}))).as_ref())?;
                }
                let mut append = EndWriter::new(c, &name, true)?;
                read_items(format, input, flag, |ListJsonValue(value)| {
                    append.write(value, flag)?;
                    events::write(c, topic.event("push", || Some(json!({}))).as_ref())
                })
            })
            .await
    }
}

fn count(c: &Connection, name: &str) -> Result<i64> {
    Ok(c.query_row(
        "SELECT count(*) FROM __beaver_lists__ WHERE list_name COLLATE BINARY=?",
        [name],
        |row| row.get(0),
    )?)
}

fn normalize(index: i64, len: i64) -> i64 {
    if index < 0 { index + len } else { index }
}

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, String)> {
    Ok((row.get(0)?, row.get(1)?))
}

fn row_at(c: &Connection, name: &str, offset: i64) -> Result<Option<(String, String)>> {
    if offset < 0 {
        return Ok(None);
    }
    Ok(c.query_row(
        "SELECT item_order,item_value FROM __beaver_lists__ WHERE list_name COLLATE BINARY=? ORDER BY item_order COLLATE BINARY LIMIT 1 OFFSET ?",
        params![name, offset], read_row,
    ).optional()?)
}

fn indexed(c: &Connection, name: &str, index: i64) -> Result<(String, String)> {
    let offset = if index < 0 {
        normalize(index, count(c, name)?)
    } else {
        index
    };
    row_at(c, name, offset)?.ok_or(Error::ListIndex(index))
}

fn scan(
    c: &Connection,
    name: &str,
    (offset, limit): (i64, i64),
    flag: &AtomicBool,
    mut visit: impl FnMut(Value) -> Result<bool>,
) -> Result<()> {
    let mut statement = c.prepare_cached(
        "SELECT item_value FROM __beaver_lists__ WHERE list_name COLLATE BINARY=? ORDER BY item_order COLLATE BINARY LIMIT ? OFFSET ?",
    )?;
    let mut rows = statement.query(params![name, limit, offset])?;
    while let Some(row) = rows.next()? {
        check_cancel(flag)?;
        if !visit(parse_list_json(&row.get::<_, String>(0)?)?)? {
            break;
        }
    }
    Ok(())
}

fn clear(c: &Connection, name: &str) -> Result<()> {
    c.execute(
        "DELETE FROM __beaver_lists__ WHERE list_name COLLATE BINARY=?",
        [name],
    )?;
    Ok(())
}

fn delete(c: &Connection, name: &str, key: &str) -> Result<()> {
    c.execute(
        "DELETE FROM __beaver_lists__ WHERE list_name COLLATE BINARY=? AND item_order COLLATE BINARY=?",
        params![name, key],
    )?;
    Ok(())
}

fn encode(value: &Value) -> Result<String> {
    validate_list_depth(value).map_err(|error| Error::Invalid(error.into()))?;
    Ok(serde_json::to_string(value)?)
}

fn insert(statement: &mut Statement<'_>, name: &str, key: &str, value: &Value) -> Result<()> {
    statement.execute(params![name, key, encode(value)?])?;
    Ok(())
}

struct EndWriter<'a> {
    statement: rusqlite::CachedStatement<'a>,
    name: &'a str,
    tail: bool,
    bound: Option<String>,
}

impl<'a> EndWriter<'a> {
    fn new(c: &'a Connection, name: &'a str, tail: bool) -> Result<Self> {
        let sql = if tail {
            "SELECT max(item_order COLLATE BINARY) FROM __beaver_lists__ WHERE list_name COLLATE BINARY=?"
        } else {
            "SELECT min(item_order COLLATE BINARY) FROM __beaver_lists__ WHERE list_name COLLATE BINARY=?"
        };
        Ok(Self {
            bound: c.query_row(sql, [name], |row| row.get(0))?,
            statement: c.prepare_cached(INSERT)?,
            name,
            tail,
        })
    }

    fn write(&mut self, value: Value, flag: &AtomicBool) -> Result<()> {
        check_cancel(flag)?;
        let bound = self.bound.as_deref();
        let key = if self.tail {
            between(bound, None)?
        } else {
            between(None, bound)?
        };
        insert(&mut self.statement, self.name, &key, &value)?;
        self.bound = Some(key);
        Ok(())
    }
}
