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
use crate::sketch_format::{ENCODING_RAW, HASH_LEGACY_SHA1_MD5, Shape};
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

#[derive(Clone)]
struct State {
    value: Sketch,
    delta: Option<Sketch>,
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
                delta: None,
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

/// The sketches one root transaction has written. Nested scopes share it, and
/// a rollback puts every arena back as it was, pending addends included.
pub(crate) struct SketchJournal {
    snapshots: Mutex<HashMap<String, (Arc<Arena>, State)>>,
}

impl SketchJournal {
    pub(crate) fn new() -> Self {
        Self {
            snapshots: Mutex::new(HashMap::new()),
        }
    }

    fn record(&self, arena: &Arc<Arena>, state: &State) {
        let mut snapshots = self
            .snapshots
            .lock()
            .expect("the sketch journal is not poisoned");
        snapshots
            .entry(arena.name.clone())
            .or_insert_with(|| (arena.clone(), state.clone()));
    }

    /// Put every arena a rolled-back transaction touched back as it was.
    pub(crate) fn restore(&self) {
        let snapshots = std::mem::take(
            &mut *self
                .snapshots
                .lock()
                .expect("the sketch journal is not poisoned"),
        );
        for (_, (arena, snapshot)) in snapshots {
            *arena.lock() = snapshot;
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
            map.values()
                .filter(|arena| arena.lock().delta.is_some())
                .cloned()
                .collect()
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
        self.add_items(std::iter::once(item)).await
    }

    pub async fn add_many(&self, items: &[Vec<u8>]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        self.add_items(items.iter().map(Vec::as_slice)).await
    }

    async fn add_items<'a>(&self, items: impl Iterator<Item = &'a [u8]> + Send) -> Result<()> {
        self.ensure_writable()?;
        let arena = self.shared().await?;
        let flush_first = arena
            .lock()
            .first_pending
            .is_some_and(|first| first.elapsed() >= WINDOW);
        if flush_first {
            self.flush().await?;
        }
        let buffer = || {
            let mut state = arena.lock();
            if let Some(journal) = self.journal() {
                journal.record(&arena, &state);
            }
            for item in items {
                state.value.add(item);
                if state.delta.is_none() {
                    state.delta = Some(state.value.empty_like());
                }
                state.delta.as_mut().expect("pending sketch").add(item);
                state.pending += 1;
            }
            state.first_pending.get_or_insert_with(Instant::now);
            state.pending >= self.options.flush_every.max(1)
        };
        let full = match &self.owner {
            Owner::Database(db) => {
                // The connection lease also serializes us with a session's
                // sketch journal, so its rollback cannot undo this add.
                let _connection = db.connection.lock().await;
                buffer()
            }
            Owner::Session(session) => session.with_open_lease(buffer)?,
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
            revision: if state.exists { state.revision } else { 0 },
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
        self.persist(arena, Some(other_value)).await
    }

    /// Union the pending adds with the current row while holding the writer.
    pub async fn flush(&self) -> Result<()> {
        let arena = self.shared().await?;
        if arena.lock().delta.is_none() {
            return self.refresh(&arena).await;
        }
        self.persist(arena, None).await
    }

    async fn persist(&self, arena: Arc<Arena>, other: Option<Sketch>) -> Result<()> {
        let name = self.name.clone();
        let options = self.options;
        self.write(arena, move |c, state| {
            if state.delta.is_none() && other.is_none() {
                return Ok(state.clone());
            }
            let mut value =
                sketch_schema::load(c, &name)?.unwrap_or_else(|| state.value.empty_like());
            let shape = value.shape();
            if options.explicit && !fits(&options, shape)? {
                return Err(mismatch(&name, shape));
            }
            if let Some(delta) = &state.delta {
                value.merge(delta)?;
            }
            if let Some(other) = other {
                value.merge(&other)?;
            }
            let shape = value.shape();
            c.execute(
                "INSERT INTO __beaver_sketches__(name, type, capacity, error_rate, data)
                 VALUES (?1, 'approx_set', ?2, ?3, ?4)
                 ON CONFLICT(name) DO UPDATE SET data=excluded.data,
                   capacity=excluded.capacity, error_rate=excluded.error_rate",
                rusqlite::params![
                    name,
                    shape.capacity as i64,
                    shape.membership as f64,
                    value.to_bytes()
                ],
            )?;
            Ok(State {
                value,
                delta: None,
                pending: 0,
                first_pending: None,
                revision: bump_revision(c, &name)?,
                exists: true,
            })
        })
        .await
    }

    /// Delete the payload and empty the arena. Keep the revision increasing
    /// so an already open handle can tell a clear and recreation apart.
    pub async fn clear(&self) -> Result<()> {
        self.ensure_writable()?;
        let arena = self.shared().await?;
        let name = self.name.clone();
        let options = self.options;
        self.write(arena, move |c, state| {
            // Re-read the committed row under the writer. A concurrent writer
            // may have replaced or removed it after shared() checked the
            // arena; a mismatch must be refused before the DELETE, never
            // after it.
            let stored = sketch_schema::load(c, &name)?;
            let empty = match &stored {
                Some(value) => {
                    let shape = value.shape();
                    if options.explicit && !fits(&options, shape)? {
                        return Err(mismatch(&name, shape));
                    }
                    value.empty_like()
                }
                // Omitted options adopt the shape the arena already holds.
                None => state.value.empty_like(),
            };
            c.execute("DELETE FROM __beaver_sketches__ WHERE name = ?1", [&name])?;
            Ok(State {
                value: empty,
                delta: None,
                pending: 0,
                first_pending: None,
                revision: bump_revision(c, &name)?,
                exists: false,
            })
        })
        .await
    }

    /// Keep the arena locked through the SQL commit (or the session's
    /// savepoint release). The worker publishes the new state even if the
    /// caller goes away after commit. Before commit the pending window stays
    /// intact, including while SQLite waits for a writer.
    async fn write(
        &self,
        arena: Arc<Arena>,
        operation: impl FnOnce(&rusqlite::Connection, &State) -> Result<State> + Send + 'static,
    ) -> Result<()> {
        self.ensure_writable()?;
        let cursors = self.db.write_cursors.clone();
        match &self.owner {
            Owner::Database(db) => {
                db.acquire(Some(true), db.timeout, move |mut lease, wait| {
                    let run = || {
                        let mut state = arena.lock();
                        let c = lease.connection();
                        let updated = operation(c, &state)?;
                        crate::check_cancel(&wait.cancelled)?;
                        c.execute_batch("COMMIT")?;
                        *state = updated;
                        Ok(())
                    };
                    #[cfg(not(target_arch = "wasm32"))]
                    return wait.run(run);
                    #[cfg(target_arch = "wasm32")]
                    run()
                })
                .await
            }
            Owner::Session(session) => {
                let journal = session.journal().clone();
                session
                    .run(move |c, flag| {
                        cursors.finish_statements(c, flag)?;
                        let savepoint = c.savepoint()?;
                        #[cfg(not(target_arch = "wasm32"))]
                        crate::operation::reserve_write(&savepoint)?;
                        let mut state = arena.lock();
                        let updated = operation(&savepoint, &state)?;
                        crate::check_cancel(flag)?;
                        savepoint.commit()?;
                        journal.record(&arena, &state);
                        *state = updated;
                        Ok(())
                    })
                    .await
            }
        }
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
        if let Owner::Session(session) = &self.owner {
            if !session.is_open() {
                return Err(Error::SessionClosed);
            }
        }
        if let Some(arena) = self.db.sketches().lock().await.get(&self.name).cloned() {
            if self.options.explicit {
                self.check_options(arena.lock().value.shape())?;
            }
            return Ok(arena);
        }
        let name = self.name.clone();
        let options = self.options;
        let read_only = self.db.read_only();
        let (value, revision, exists) = self
            .run(false, move |c, _| {
                let revision = revision(c, &name)?;
                match sketch_schema::load(c, &name)? {
                    Some(value) => {
                        let shape = value.shape();
                        if options.explicit && !fits(&options, shape)? {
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
                                let shape = value.shape();
                                if options.explicit && !fits(&options, shape)? {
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
        let mut map = self.db.sketches().lock().await;
        let arena = map.entry(self.name.clone()).or_insert(arena);
        if self.options.explicit {
            self.check_options(arena.lock().value.shape())?;
        }
        Ok(arena.clone())
    }

    /// Refresh the committed base and reapply only this arena's pending delta.
    async fn refresh(&self, arena: &Arc<Arena>) -> Result<()> {
        let arena = arena.clone();
        let options = self.options;
        self.run(false, move |c, _| {
            let mut state = arena.lock();
            let revision = revision(c, &arena.name)?;
            if revision != state.revision {
                let stored = sketch_schema::load(c, &arena.name)?;
                let exists = stored.is_some();
                let mut value = match stored {
                    Some(value) => {
                        let shape = value.shape();
                        if options.explicit && !fits(&options, shape)? {
                            return Err(mismatch(&arena.name, shape));
                        }
                        value
                    }
                    None => state.value.empty_like(),
                };
                if let Some(delta) = &state.delta {
                    value.merge(delta)?;
                }
                state.value = value;
                state.revision = revision;
                state.exists = exists;
            }
            Ok(())
        })
        .await
    }

    fn check_options(&self, shape: Shape) -> Result<()> {
        // The caller only asks when the options are explicit.
        if !fits(&self.options, shape)? {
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

fn revision(c: &rusqlite::Connection, name: &str) -> Result<i64> {
    Ok(c.query_row(
        "SELECT revision FROM __beaver_sketch_state__ WHERE name = ?1",
        [name],
        |row| row.get(0),
    )
    .optional()?
    .unwrap_or(0))
}

fn bump_revision(c: &rusqlite::Connection, name: &str) -> Result<i64> {
    c.execute(
        "INSERT INTO __beaver_sketch_state__(name, revision) VALUES (?1, 1)
         ON CONFLICT(name) DO UPDATE SET revision = revision + 1",
        [name],
    )?;
    Ok(c.query_row(
        "SELECT revision FROM __beaver_sketch_state__ WHERE name = ?1",
        [name],
        |row| row.get(0),
    )?)
}

fn mismatch(name: &str, shape: Shape) -> Error {
    Error::Invalid(format!(
        "sketch {name:?} was created with different options: {} registers, {} bits, capacity {}",
        shape.m, shape.bits, shape.capacity
    ))
}

/// Whether explicit options describe the stored payload. The comparison is by
/// the geometry the payload actually has (parts, capacity, register count,
/// filter bits and probes, encoding), not by the float the caller passed: a
/// rate that derives the same geometry is the same sketch, and the stored rate
/// is the only record of what was originally requested.
///
/// A 2.5 archive used one float64 column for both dials and computed its
/// geometry from that value, so its shape is rebuilt from the full float64 and
/// its item contract (`ENCODING_JSON_25`) is not interchangeable with a 3.0
/// canonical-JSON request.
fn fits(options: &SketchOptions, shape: Shape) -> Result<bool> {
    let requested = if shape.hash == HASH_LEGACY_SHA1_MD5 {
        if options.encoding != ENCODING_RAW {
            return Ok(false);
        }
        let (Some(membership), Some(count)) = (options.membership, options.count) else {
            return Ok(false);
        };
        if membership != count {
            return Ok(false);
        }
        Shape::legacy(options.capacity, count)?
    } else {
        Shape::new(
            options.capacity,
            options.membership,
            options.count,
            options.encoding,
        )?
    };
    Ok(requested.flags == shape.flags
        && requested.encoding == shape.encoding
        && requested.m == shape.m
        && requested.bits == shape.bits
        && requested.k == shape.k
        && requested.capacity == shape.capacity)
}
