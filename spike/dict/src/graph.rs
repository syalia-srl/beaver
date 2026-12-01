//! Directed edges in the released `__beaver_edges__` table.
//!
//! One row per `(collection, source, target, label)`. Metadata is the raw JSON
//! text 2.5 stored; the host parses and validates it. Linking the same key
//! replaces the row, while a different label between the same pair is a
//! separate edge. Traversal is explicit about order so a call sees the same
//! sequence 2.5's covering primary-key scan returned.

use crate::{Database, Error, Result, Session, events, operation::Owner};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;
use std::sync::atomic::AtomicBool;

#[derive(Clone)]
pub struct Graph {
    owner: Owner,
    name: String,
}

/// One stored edge. `metadata` is the raw JSON text in the row; the host parses
/// it so a hand-written row that is not JSON fails at the client that reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct Edge {
    pub source: String,
    pub target: String,
    pub label: String,
    pub metadata: Option<String>,
}

impl Database {
    pub fn graph(&self, name: &str) -> Result<Graph> {
        Graph::new(Owner::Database(self.clone()), name)
    }
}

impl Session {
    pub fn graph(&self, name: &str) -> Result<Graph> {
        Graph::new(Owner::Session(self.borrowed()), name)
    }
}

const LOOKUP: &str = "SELECT metadata FROM __beaver_edges__
                      WHERE collection=? AND source_item_id=? AND target_item_id=?
                        AND label=?";
const LINK: &str = "INSERT OR REPLACE INTO __beaver_edges__
                    (collection, source_item_id, target_item_id, label, metadata)
                    VALUES (?,?,?,?,?)";
const UNLINK: &str = "DELETE FROM __beaver_edges__
                      WHERE collection=? AND source_item_id=? AND target_item_id=?
                        AND label=?";
const LINKED: &str = "SELECT EXISTS(SELECT 1 FROM __beaver_edges__
                      WHERE collection=? AND source_item_id=? AND target_item_id=?
                        AND label=?)";
const COUNT: &str = "SELECT COUNT(*) FROM __beaver_edges__ WHERE collection=?";
const CLEAR: &str = "DELETE FROM __beaver_edges__ WHERE collection=?";

impl Graph {
    fn new(owner: Owner, name: &str) -> Result<Self> {
        if name.is_empty() {
            return Err(Error::Invalid("graph name must be nonempty".into()));
        }
        Ok(Self {
            owner,
            name: name.into(),
        })
    }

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
        notices: Vec<events::AutoEvent>,
        operation: impl FnOnce(&Connection, &str, &AtomicBool) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let name = self.name.clone();
        self.owner
            .operate_notify(notices, move |c, flag| operation(c, &name, flag))
            .await
    }

    fn topic(&self) -> events::Topic {
        events::topic(&self.owner.database(), "graph", &self.name)
    }

    /// Create or replace one directed edge and its metadata text.
    pub async fn link(
        &self,
        source: String,
        target: String,
        label: String,
        metadata: Option<String>,
    ) -> Result<()> {
        let notices = self
            .topic()
            .event(
                "link",
                json!({"source": &source, "target": &target, "label": &label}),
            )
            .into_iter()
            .collect();
        self.operate_notify(notices, move |c, name, _| {
            insert(c, name, &source, &target, &label, metadata.as_deref())
        })
        .await
    }

    /// Remove one edge. Removing a missing edge is a no-op, as in 2.5.
    pub async fn unlink(&self, source: &str, target: &str, label: &str) -> Result<()> {
        let (source, target, label) = (source.to_owned(), target.to_owned(), label.to_owned());
        let notices = self
            .topic()
            .event(
                "unlink",
                json!({"source": &source, "target": &target, "label": &label}),
            )
            .into_iter()
            .collect();
        self.operate_notify(notices, move |c, name, _| {
            let values = params![name, source, target, label];
            c.execute(UNLINK, values)?;
            Ok(())
        })
        .await
    }

    /// Whether one exact edge exists.
    pub async fn linked(&self, source: &str, target: &str, label: &str) -> Result<bool> {
        let (source, target, label) = (source.to_owned(), target.to_owned(), label.to_owned());
        self.operate(false, move |c, name, _| {
            let values = params![name, source, target, label];
            let mut statement = c.prepare_cached(LINKED)?;
            let exists = statement.query_row(values, |row| row.get(0))?;
            Ok(exists)
        })
        .await
    }

    /// One edge with its raw metadata. A missing edge is `Error::Missing` with
    /// the 2.5 message.
    pub async fn get(&self, source: &str, target: &str, label: &str) -> Result<Edge> {
        let (wanted_source, wanted_target, wanted_label) =
            (source.to_owned(), target.to_owned(), label.to_owned());
        self.operate(false, move |c, name, _| {
            let values = params![name, wanted_source, wanted_target, wanted_label];
            let mut statement = c.prepare_cached(LOOKUP)?;
            let metadata = statement
                .query_row(values, |row| row.get(0))
                .optional()?
                .ok_or_else(|| missing(&wanted_source, &wanted_target, &wanted_label))?;
            Ok(Edge {
                source: wanted_source,
                target: wanted_target,
                label: wanted_label,
                metadata,
            })
        })
        .await
    }

    /// Targets reachable from `source`, in primary-key order. Duplicates stay:
    /// two labels between the same pair yield two rows. An empty label is no
    /// filter, as in 2.5.
    pub async fn children(&self, source: &str, label: Option<&str>) -> Result<Vec<String>> {
        self.traverse(false, source, label).await
    }

    /// Sources that reach `target`, in primary-key order. Duplicates stay.
    pub async fn parents(&self, target: &str, label: Option<&str>) -> Result<Vec<String>> {
        self.traverse(true, target, label).await
    }

    async fn traverse(
        &self,
        reverse: bool,
        fixed: &str,
        label: Option<&str>,
    ) -> Result<Vec<String>> {
        let fixed = fixed.to_owned();
        let label = label.filter(|value| !value.is_empty()).map(str::to_owned);
        self.operate(false, move |c, name, _| {
            let column = if reverse {
                "source_item_id"
            } else {
                "target_item_id"
            };
            let key = if reverse {
                "target_item_id"
            } else {
                "source_item_id"
            };
            let order = if reverse {
                "ORDER BY source_item_id, target_item_id, label"
            } else {
                "ORDER BY target_item_id, label"
            };
            let index = if reverse {
                " INDEXED BY idx_edges_target"
            } else {
                ""
            };
            let mut query = format!(
                "SELECT {column} FROM __beaver_edges__{index}
                 WHERE collection=? AND {key}=?"
            );
            if label.is_some() {
                query.push_str(" AND label=?");
            }
            query.push(' ');
            query.push_str(order);
            let mut statement = c.prepare_cached(&query)?;
            let mut rows = match &label {
                Some(label) => statement.query(params![name, fixed, label])?,
                None => statement.query(params![name, fixed])?,
            };
            let mut values = Vec::new();
            while let Some(row) = rows.next()? {
                values.push(row.get(0)?);
            }
            Ok(values)
        })
        .await
    }

    /// Full edges out of `source`, in primary-key order. Metadata stays raw.
    pub async fn edges(&self, source: &str, label: Option<&str>) -> Result<Vec<Edge>> {
        let source = source.to_owned();
        let label = label.filter(|value| !value.is_empty()).map(str::to_owned);
        self.operate(false, move |c, name, _| {
            let mut query = String::from(
                "SELECT target_item_id, label, metadata FROM __beaver_edges__
                 WHERE collection=? AND source_item_id=?",
            );
            if label.is_some() {
                query.push_str(" AND label=?");
            }
            query.push_str(" ORDER BY target_item_id, label");
            let mut statement = c.prepare_cached(&query)?;
            let mut rows = match &label {
                Some(label) => statement.query(params![name, source, label])?,
                None => statement.query(params![name, source])?,
            };
            let mut edges = Vec::new();
            while let Some(row) = rows.next()? {
                edges.push(Edge {
                    source: source.clone(),
                    target: row.get(0)?,
                    label: row.get(1)?,
                    metadata: row.get(2)?,
                });
            }
            Ok(edges)
        })
        .await
    }

    pub async fn count(&self) -> Result<u64> {
        self.operate(false, |c, name, _| {
            let mut statement = c.prepare_cached(COUNT)?;
            let count: i64 = statement.query_row([name], |row| row.get(0))?;
            Ok(count as u64)
        })
        .await
    }

    /// Remove every edge in this collection. Idempotent.
    pub async fn clear(&self) -> Result<()> {
        self.operate(true, |c, name, _| {
            c.execute(CLEAR, [name])?;
            Ok(())
        })
        .await
    }
}

fn missing(source: &str, target: &str, label: &str) -> Error {
    Error::Missing(format!("Edge not found: {source} -[{label}]-> {target}"))
}

fn insert(
    c: &Connection,
    name: &str,
    source: &str,
    target: &str,
    label: &str,
    metadata: Option<&str>,
) -> Result<()> {
    if c.prepare_cached(LINK)?
        .execute(params![name, source, target, label, metadata])?
        != 1
    {
        return Err(Error::Invalid("edge was not stored".into()));
    }
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "graph_coverage_tests.rs"]
mod coverage_tests;
