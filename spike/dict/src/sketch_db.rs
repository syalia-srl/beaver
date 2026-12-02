//! The sketch manager: one arena per name, a flush window, a revision so a
//! second process can tell its copy is stale, and `clear` that actually
//! deletes.
//!
//! The arena lives on the `Database`, not on the manager, so two managers for
//! the same name in one process share it. Writes reach the file when a batch
//! exits, on `flush()`, on `flush_sketches()` before a close, after 10,000
//! pending addends, or one second after the first one, whichever comes first.

use crate::operation::Owner;
use crate::sketch::{Sketch, SketchOptions};
use crate::sketch_schema;
use crate::{Database, Error, Result};
use rusqlite::OptionalExtension;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use web_time::Instant;

/// How long a pending addend may wait for the file.
const WINDOW: std::time::Duration = std::time::Duration::from_secs(1);

pub(crate) type ArenaMap = async_lock::Mutex<HashMap<String, Arc<Arena>>>;

pub(crate) fn arena_map() -> ArenaMap {
    async_lock::Mutex::new(HashMap::new())
}

/// One sketch in one process: its value, what is not yet on disk, and the
/// revision its copy came from.
pub struct Arena {
    pub(crate) name: String,
    pub(crate) options: SketchOptions,
    state: Mutex<State>,
}

struct State {
    value: Sketch,
    pending: u64,
    first_pending: Option<Instant>,
    revision: i64,
    exists: bool,
}

impl Arena {
    fn new(
        name: String,
        options: SketchOptions,
        value: Sketch,
        revision: i64,
        exists: bool,
    ) -> Self {
        Self {
            name,
            options,
            state: Mutex::new(State {
                value,
                pending: 0,
                first_pending: None,
                revision,
                exists,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("the sketch arena is not poisoned")
    }
}

/// What a sketch looked like before a transaction first touched it.
struct Snapshot {
    value: Sketch,
    pending: u64,
    first_pending: Option<Instant>,
    revision: i64,
    exists: bool,
}

/// The sketches one root transaction has written. Nested scopes share it, and
/// a rollback puts every arena back as it was, pending addends included.
pub(crate) struct SketchJournal {
    snapshots: Mutex<HashMap<String, Snapshot>>,
}

impl SketchJournal {
    pub(crate) fn new() -> Self {
        Self {
            snapshots: Mutex::new(HashMap::new()),
        }
    }

    fn record(&self, name: &str, state: &State) {
        let mut snapshots = self
            .snapshots
            .lock()
            .expect("the sketch journal is not poisoned");
        snapshots
            .entry(name.to_string())
            .or_insert_with(|| Snapshot {
                value: state.value.clone(),
                pending: state.pending,
                first_pending: state.first_pending,
                revision: state.revision,
                exists: state.exists,
            });
    }

    /// Put every arena a rolled-back transaction touched back as it was.
    pub(crate) fn restore(&self, arenas: &HashMap<String, Arc<Arena>>) {
        let snapshots = std::mem::take(
            &mut *self
                .snapshots
                .lock()
                .expect("the sketch journal is not poisoned"),
        );
        for (name, snapshot) in snapshots {
            // A recorded name came from this map, and it never evicts.
            let arena = arenas
                .get(&name)
                .expect("a recorded sketch always has an arena");
            let mut state = arena.lock();
            state.value = snapshot.value;
            state.pending = snapshot.pending;
            state.first_pending = snapshot.first_pending;
            state.revision = snapshot.revision;
            state.exists = snapshot.exists;
        }
    }

    pub(crate) fn clear(&self) {
        self.snapshots
            .lock()
            .expect("the sketch journal is not poisoned")
            .clear();
    }
}

/// What `stats()` reports: the shape, the filter's fill, the estimate and what
/// is still only in memory.
#[derive(Debug, Clone)]
pub struct SketchStats {
    pub exists: bool,
    pub bytes: usize,
    pub pending: u64,
    pub revision: i64,
    pub saturated: bool,
    pub capacity: u64,
    pub membership_error: f32,
    pub count_error: f32,
    pub encoding: u8,
    pub bits: u64,
    pub probes: u8,
    pub fill: f64,
    pub false_positive_rate: f64,
    pub precision: u8,
    pub registers: u64,
    pub estimate: u64,
}

/// One named sketch. Cheap to clone: everything shared lives on the database.
#[derive(Clone)]
pub struct SketchStore {
    db: Database,
    owner: Owner,
    name: String,
    options: SketchOptions,
}

impl Database {
    /// Open (or plan) one sketch. Reads never create a row; the first write
    /// does. Explicit options that disagree with the stored shape are refused.
    pub fn sketch(&self, name: &str, options: SketchOptions) -> Result<SketchStore> {
        SketchStore::open(self.clone(), Owner::Database(self.clone()), name, options)
    }

    /// Write every sketch that still holds pending addends. The Python facade
    /// calls this before it closes the file.
    pub async fn flush_sketches(&self) -> Result<()> {
        let arenas: Vec<Arc<Arena>> = {
            let map = self.sketches().lock().await;
            map.values().cloned().collect()
        };
        for arena in arenas {
            SketchStore {
                db: self.clone(),
                owner: Owner::Database(self.clone()),
                name: arena.name.clone(),
                options: arena.options,
            }
            .flush()
            .await?;
        }
        Ok(())
    }
}

impl SketchStore {
    pub(crate) fn open(
        db: Database,
        owner: Owner,
        name: &str,
        options: SketchOptions,
    ) -> Result<Self> {
        if name.is_empty() {
            return Err(Error::Invalid("sketch name must not be empty".into()));
        }
        Ok(Self {
            db,
            owner,
            name: name.to_string(),
            options,
        })
    }

    fn journal(&self) -> Option<&Arc<SketchJournal>> {
        match &self.owner {
            Owner::Session(session) => Some(session.journal()),
            Owner::Database(_) => None,
        }
    }

    /// Remember the arena before a transaction's first write to it.
    fn record(&self, arena: &Arc<Arena>) {
        if let Some(journal) = self.journal() {
            journal.record(&self.name, &arena.lock());
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn options(&self) -> SketchOptions {
        self.options
    }

    /// A read-only open never folds an addend into the in-memory arena and
    /// defers the error to a later flush: the caller hears about the write now.
    fn ensure_writable(&self) -> Result<()> {
        if self.db.read_only() {
            Err(Error::ReadOnly)
        } else {
            Ok(())
        }
    }

    /// Hash one item and fold it into both structures.
    pub async fn add(&self, item: &[u8]) -> Result<()> {
        self.ensure_writable()?;
        let arena = self.shared().await?;
        self.record(&arena);
        let flush_first = arena
            .lock()
            .first_pending
            .is_some_and(|first| first.elapsed() >= WINDOW);
        if flush_first {
            self.flush().await?;
        }
        let full = {
            let mut state = arena.lock();
            state.value.add(item);
            state.pending += 1;
            if state.first_pending.is_none() {
                state.first_pending = Some(Instant::now());
            }
            state.pending >= self.options.flush_every.max(1)
        };
        if full {
            self.flush().await?;
        }
        Ok(())
    }

    pub async fn add_many(&self, items: &[Vec<u8>]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        self.ensure_writable()?;
        let arena = self.shared().await?;
        self.record(&arena);
        let flush_first = arena
            .lock()
            .first_pending
            .is_some_and(|first| first.elapsed() >= WINDOW);
        if flush_first {
            self.flush().await?;
        }
        let full = {
            let mut state = arena.lock();
            for item in items {
                state.value.add(item);
            }
            state.pending += items.len() as u64;
            if state.first_pending.is_none() {
                state.first_pending = Some(Instant::now());
            }
            state.pending >= self.options.flush_every.max(1)
        };
        if full {
            self.flush().await?;
        }
        Ok(())
    }

    /// `true` only when no bit was ever set for this item. `cached` skips the
    /// revision read, for a loop that knows it is the only writer.
    pub async fn contains(&self, item: &[u8], cached: bool) -> Result<bool> {
        let arena = self.shared().await?;
        if !cached {
            self.refresh(&arena).await?;
        }
        let state = arena.lock();
        state.value.contains(item)
    }

    pub async fn contains_many(&self, items: &[Vec<u8>], cached: bool) -> Result<Vec<bool>> {
        let arena = self.shared().await?;
        if !cached {
            self.refresh(&arena).await?;
        }
        let state = arena.lock();
        items
            .iter()
            .map(|item| state.value.contains(item))
            .collect()
    }

    /// The estimated number of distinct items.
    pub async fn count(&self) -> Result<u64> {
        let arena = self.shared().await?;
        self.refresh(&arena).await?;
        arena.lock().value.count()
    }

    pub async fn stats(&self) -> Result<SketchStats> {
        let arena = self.shared().await?;
        self.refresh(&arena).await?;
        let state = arena.lock();
        let value = &state.value;
        let shape = value.shape();
        Ok(SketchStats {
            exists: state.exists,
            bytes: shape.bytes(),
            pending: state.pending,
            revision: state.revision,
            saturated: value.saturated(),
            capacity: shape.capacity,
            membership_error: shape.membership,
            count_error: shape.count,
            encoding: shape.encoding,
            bits: shape.bits,
            probes: shape.k,
            fill: value.fill(),
            false_positive_rate: value.false_positive_rate(),
            precision: shape.precision(),
            registers: shape.m,
            estimate: value.count().unwrap_or(0),
        })
    }

    /// Fold another sketch into this one. Both must have the same shape and
    /// encoding; the other one is flushed but otherwise left as it is.
    pub async fn merge(&self, other: &SketchStore) -> Result<()> {
        self.ensure_writable()?;
        if other.name() == self.name() {
            return Err(Error::Invalid(
                "a sketch cannot be merged into itself".into(),
            ));
        }
        if matches!(&self.owner, Owner::Session(_)) != matches!(&other.owner, Owner::Session(_)) {
            return Err(Error::Invalid(
                "a sketch in a transaction cannot merge with one outside it".into(),
            ));
        }
        other.flush().await?;
        let theirs = other.bytes().await?;
        let other_value = Sketch::from_bytes(&theirs)?;
        let arena = self.shared().await?;
        self.record(&arena);
        self.refresh(&arena).await?;
        {
            let mut state = arena.lock();
            state.value.merge(&other_value)?;
            if state.first_pending.is_none() {
                state.first_pending = Some(Instant::now());
            }
        }
        self.flush().await
    }

    /// Write the blob and bump the revision in one transaction.
    pub async fn flush(&self) -> Result<()> {
        let arena = self.shared().await?;
        if self.db.read_only() {
            // A read-only `bytes()` may flush an unchanged, loaded arena.
            // There is nothing to write then; any pending addend is a write.
            if arena.lock().pending == 0 {
                return Ok(());
            }
            return Err(Error::ReadOnly);
        }
        self.record(&arena);
        let (bytes, pending, capacity, error) = {
            let mut state = arena.lock();
            if !state.exists && state.pending == 0 {
                return Ok(());
            }
            let shape = state.value.shape();
            let snapshot = (
                state.value.to_bytes(),
                state.pending,
                shape.capacity,
                shape.membership as f64,
            );
            // The addends are handed to the write now; an add that lands while
            // the transaction runs opens the next window instead of being
            // subtracted twice.
            state.pending = 0;
            state.first_pending = None;
            snapshot
        };
        let name = self.name().to_string();
        let outcome = self
            .run(true, move |c, _| {
                c.execute(
                    "INSERT INTO __beaver_sketches__(name, type, capacity, error_rate, data)
                     VALUES (?1, 'approx_set', ?2, ?3, ?4)
                     ON CONFLICT(name) DO UPDATE SET data=excluded.data,
                       capacity=excluded.capacity, error_rate=excluded.error_rate",
                    rusqlite::params![name, capacity as i64, error, bytes],
                )?;
                c.execute(
                    "INSERT INTO __beaver_sketch_state__(name, revision) VALUES (?1, 1)
                     ON CONFLICT(name) DO UPDATE SET revision = revision + 1",
                    [&name],
                )?;
                let revision: i64 = c.query_row(
                    "SELECT revision FROM __beaver_sketch_state__ WHERE name = ?1",
                    [&name],
                    |row| row.get(0),
                )?;
                Ok(revision)
            })
            .await;
        match outcome {
            Ok(revision) => {
                let mut state = arena.lock();
                state.revision = revision;
                state.exists = true;
                Ok(())
            }
            Err(error) => {
                let mut state = arena.lock();
                state.pending += pending;
                if pending > 0 {
                    state.first_pending = Some(Instant::now());
                }
                Err(error)
            }
        }
    }

    /// Delete the sketch from the file and empty the arena. This is the call
    /// 2.5 got wrong: it emptied a copy and never wrote it.
    pub async fn clear(&self) -> Result<()> {
        self.ensure_writable()?;
        let arena = self.shared().await?;
        self.record(&arena);
        let name = self.name().to_string();
        self.run(true, move |c, _| {
            c.execute("DELETE FROM __beaver_sketches__ WHERE name = ?1", [&name])?;
            c.execute(
                "DELETE FROM __beaver_sketch_state__ WHERE name = ?1",
                [&name],
            )?;
            Ok(())
        })
        .await?;
        let mut state = arena.lock();
        state.value = Sketch::new(self.options)?;
        state.pending = 0;
        state.first_pending = None;
        state.revision = 0;
        state.exists = false;
        Ok(())
    }

    /// The stored bytes, after flushing anything pending.
    pub async fn bytes(&self) -> Result<Vec<u8>> {
        self.flush().await?;
        let arena = self.shared().await?;
        Ok(arena.lock().value.to_bytes())
    }

    /// The shared arena for this name, loading it from the file the first time
    /// and adopting the arena another manager in this process already built.
    async fn shared(&self) -> Result<Arc<Arena>> {
        let mut map = self.db.sketches().lock().await;
        if let Some(arena) = map.get(&self.name) {
            if self.options.explicit {
                let shape = arena.lock().value.shape();
                self.check_options(shape)?;
            }
            return Ok(arena.clone());
        }
        let name = self.name.clone();
        let options = self.options;
        let read_only = self.db.read_only();
        let (value, revision, exists) = self
            .run(false, move |c, _| {
                let revision: i64 = c
                    .query_row(
                        "SELECT revision FROM __beaver_sketch_state__ WHERE name = ?1",
                        [&name],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or(0);
                match sketch_schema::load(c, &name)? {
                    Some(value) => {
                        if options.explicit && !fits(&options, value.shape()) {
                            let shape = value.shape();
                            return Err(mismatch(&name, shape));
                        }
                        Ok((value, revision, true))
                    }
                    None if read_only => {
                        // A 2.5 archive upgraded into the private snapshot left
                        // its sketches aside. Read them through the old hash
                        // instead of reporting a fresh empty sketch.
                        match sketch_schema::load_legacy(c, &name)? {
                            Some(value) => {
                                if options.explicit && !fits(&options, value.shape()) {
                                    let shape = value.shape();
                                    return Err(mismatch(&name, shape));
                                }
                                Ok((value, revision, true))
                            }
                            None => Ok((Sketch::new(options)?, revision, false)),
                        }
                    }
                    None => Ok((Sketch::new(options)?, revision, false)),
                }
            })
            .await?;
        let arena = Arc::new(Arena::new(
            self.name.clone(),
            options,
            value,
            revision,
            exists,
        ));
        map.insert(self.name.clone(), arena.clone());
        Ok(arena)
    }

    /// Pick up a write another process made: reload, and if this arena has
    /// pending addends, fold them into the reloaded value instead of losing
    /// them (a union is commutative, so this is exact).
    async fn refresh(&self, arena: &Arc<Arena>) -> Result<()> {
        let current = arena.lock().revision;
        let name = self.name.clone();
        let stored = self
            .run(false, move |c, _| {
                let revision: i64 = c
                    .query_row(
                        "SELECT revision FROM __beaver_sketch_state__ WHERE name = ?1",
                        [&name],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or(0);
                if revision == current {
                    return Ok(None);
                }
                Ok(Some((revision, sketch_schema::load(c, &name)?)))
            })
            .await?;
        if let Some((revision, stored)) = stored {
            let mut state = arena.lock();
            match stored {
                Some(value) if state.pending > 0 => state.value.merge(&value)?,
                Some(value) => state.value = value,
                None => state.value = Sketch::new(self.options)?,
            }
            state.revision = revision;
            state.exists = revision > 0;
        }
        Ok(())
    }

    fn check_options(&self, shape: crate::sketch_format::Shape) -> Result<()> {
        // The caller only asks when the options are explicit.
        if !fits(&self.options, shape) {
            return Err(mismatch(&self.name, shape));
        }
        Ok(())
    }

    async fn run<T: Send + 'static>(
        &self,
        write: bool,
        operation: impl FnOnce(&rusqlite::Connection, &std::sync::atomic::AtomicBool) -> Result<T>
        + Send
        + 'static,
    ) -> Result<T> {
        self.owner.operate(write, operation).await
    }
}

fn mismatch(name: &str, shape: crate::sketch_format::Shape) -> Error {
    Error::Invalid(format!(
        "sketch {name:?} was created with different options: {} registers, {} bits, capacity {}",
        shape.m, shape.bits, shape.capacity
    ))
}

fn fits(options: &SketchOptions, shape: crate::sketch_format::Shape) -> bool {
    let filter = options.membership.is_some();
    let registers = options.count.is_some();
    let encoding = options.encoding == shape.encoding;
    filter == shape.has_filter()
        && registers == shape.has_registers()
        && encoding
        && (!filter || options.capacity == shape.capacity)
}
