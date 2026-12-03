//! Copy a beaver 1.x archive into a genuine 2.5 database.
//!
//! The released 2.5 migrator reads the legacy tables with a read-only
//! connection and writes a new 2.5 file. This module does the same work with
//! the native engine. The source is resolved to one canonical path and read
//! through one SQLite read-only transaction, so planning and the row stream see
//! the same committed snapshot and SQLite itself performs lock acquisition and
//! journal/WAL recovery. No `VACUUM INTO` image is materialized in a system
//! temporary directory.
//!
//! The destination is written to a staging file in the destination directory,
//! fsynced, chmodded to the caller's umask, then linked into place with a
//! no-clobber operation and the parent directory is fsynced. The source is
//! never written.
//!
//! A source on media that cannot take SQLite's shared read lock is refused by
//! default. `immutable=True` is an explicit caller contract that no writer
//! exists or will ever exist; it is never inferred from permission bits, a
//! symlink's location, or sidecar sizes.
//!
//! The 2.5 shape is deliberate. Contract C8 keeps 1.x -> 2.5 -> 3.0 as the
//! supported chain: 2.5 reads the copy directly, and 3.0 opens it through its
//! ordinary 2.5-archive path. A direct 1.x -> 3.0 format is not implied.

use crate::{Error, Result};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use serde_json::Value as Json;
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The 1.x table names. Their presence is the positive 1.x signal: 2.x and
/// 3.0 only ever write dunder names.
pub(crate) const LEGACY_1X_TABLES: [&str; 15] = [
    "beaver_blobs",
    "beaver_collection_versions",
    "beaver_collections",
    "beaver_dicts",
    "beaver_edges",
    "beaver_fts_index",
    "beaver_lists",
    "beaver_lock_waiters",
    "beaver_logs",
    "beaver_manager_versions",
    "beaver_priority_queues",
    "beaver_pubsub_log",
    "beaver_sketches",
    "beaver_trigrams",
    "beaver_vector_change_log",
];

/// 1.x tables whose columns are copied straight into the 2.5 table.
pub(crate) const STRAIGHT_COPY: [(&str, &str, &[&str]); 5] = [
    (
        "beaver_blobs",
        "__beaver_blobs__",
        &["store_name", "key", "data", "metadata"],
    ),
    (
        "beaver_logs",
        "__beaver_logs__",
        &["log_name", "timestamp", "data"],
    ),
    (
        "beaver_priority_queues",
        "__beaver_priority_queues__",
        &["queue_name", "priority", "timestamp", "data"],
    ),
    (
        "beaver_sketches",
        "__beaver_sketches__",
        &["name", "type", "capacity", "error_rate", "data"],
    ),
    (
        "beaver_edges",
        "__beaver_edges__",
        &[
            "collection",
            "source_item_id",
            "target_item_id",
            "label",
            "metadata",
        ],
    ),
];

/// Derived 1.x indices, regenerated from the migrated data instead of copied.
pub(crate) const REBUILT: [(&str, &str); 2] = [
    (
        "beaver_fts_index",
        "derived full-text index; regenerated from migrated documents",
    ),
    (
        "beaver_trigrams",
        "derived fuzzy index, incompatible 1.x schema; regenerated",
    ),
];

/// Tables with no meaningful 2.5 counterpart.
pub(crate) const DROPPED: [(&str, &str); 5] = [
    (
        "beaver_collection_versions",
        "cache-invalidation bookkeeping, meaningless across the version boundary",
    ),
    (
        "beaver_manager_versions",
        "cache-invalidation bookkeeping, 2.x starts fresh at 0",
    ),
    (
        "beaver_vector_change_log",
        "1.x incremental-index bookkeeping with no 2.x equivalent",
    ),
    (
        "beaver_lock_waiters",
        "ephemeral runtime state from a process that is no longer running",
    ),
    (
        "beaver_pubsub_log",
        "ephemeral undelivered pub/sub messages from a dead 1.x process",
    ),
];

const MODERN_STORES: [(&str, &str, &str); 4] = [
    ("dicts", "__beaver_dicts__", "dict_name"),
    ("lists", "__beaver_lists__", "list_name"),
    ("documents", "__beaver_documents__", "collection"),
    ("vectors", "__beaver_vectors__", "collection"),
];

const BATCH: usize = 500;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Compact, order-preserving base-62 keys for a copied list of known length.
///
/// A 1.x list has no 2.5 key to preserve, only an order. Chaining
/// `fracdex::between(previous, None)` extends the previous key on every row,
/// so the copied key bytes grow quadratically: 83,834 bytes for 1,000 rows and
/// 75,015,000 for 30,000 in the parent-wheel measurement. Knowing `n` up front
/// lets the copy write a compact run instead:
///
/// ```text
/// row i -> base62(2 * 62^(w-1) + 1 + 2*i), left-padded with '0' to w
/// ```
///
/// where `w` is the smallest width with `29 * 62^(w-1) >= n`. The keys are
/// still plain base-62 fractional keys: no marker, column or version changes,
/// and both released readers order them with `ORDER BY item_order`. The shape
/// is chosen for later writes through either released engine:
///
/// - every key has the same width, so no key is a prefix of another and every
///   adjacent pair has room for an `insert`;
/// - the even values stay free for inserts between neighbours;
/// - the first key's leading digit is `2`, so the released Python
///   `key_between(None, first)` returns a proper predecessor;
/// - no key ends in `0`, so a released `key_between(left, right)` never lands
///   on the adjacent-carry form `X...0` that its midpoint routine cannot go
///   below;
/// - the last key's leading digit stays below `z`, so a released `push` still
///   finds a key above it.
///
/// `compact_list_keys_are_short_ordered_and_insertable` checks the predecessor,
/// the successor and every adjacent pair at each width boundary.
///
/// Stored key bytes are `n * w` and the key work is `O(n * w)`, never
/// quadratic. The iterator holds only its cursor, so the copy stays streaming.
pub(crate) mod list_keys {
    const DIGITS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    const BASE: u128 = 62;
    /// Keys per leading digit, leaving the top of each width free.
    const HEADROOM: u128 = 29;

    fn capacity(width: usize) -> u128 {
        HEADROOM * BASE.pow((width - 1) as u32)
    }

    /// The smallest fixed width that holds `count` keys, or 0 for empty.
    pub(crate) fn width(count: u64) -> usize {
        if count == 0 {
            return 0;
        }
        let mut width = 2;
        while capacity(width) < u128::from(count) {
            width += 1;
        }
        width
    }

    /// Stream the keys for `count` rows in list order.
    pub(crate) struct CompactKeys {
        width: usize,
        value: u128,
        remaining: u64,
    }

    impl CompactKeys {
        pub(crate) fn new(count: u64) -> Self {
            let width = width(count);
            let value = if count == 0 {
                0
            } else {
                2 * BASE.pow((width - 1) as u32) + 1
            };
            Self {
                width,
                value,
                remaining: count,
            }
        }
    }

    impl Iterator for CompactKeys {
        type Item = String;

        fn next(&mut self) -> Option<String> {
            if self.remaining == 0 {
                return None;
            }
            self.remaining -= 1;
            let key = encode(self.value, self.width);
            self.value += 2;
            Some(key)
        }
    }

    fn encode(mut value: u128, width: usize) -> String {
        let mut digits = vec![b'0'; width];
        for slot in digits.iter_mut().rev() {
            *slot = DIGITS[(value % BASE) as usize];
            value /= BASE;
        }
        debug_assert_eq!(value, 0, "key does not fit the planned width");
        String::from_utf8(digits).expect("base-62 digits are ASCII")
    }
}

/// A cooperative cancellation flag shared with the caller.
///
/// The native copy checks it at every batch boundary and immediately before the
/// no-clobber publish. A cancellation that arrives before that check aborts the
/// copy and leaves no destination; one that arrives while the link is in flight
/// loses the race and the call returns the completed report.
#[derive(Clone, Debug, Default)]
pub struct MigrateCancellation {
    flag: Arc<AtomicBool>,
    notification: Arc<tokio::sync::Notify>,
}

impl MigrateCancellation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notification.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    pub(crate) async fn cancelled(&self) {
        let notified = self.notification.notified();
        if !self.is_cancelled() {
            notified.await;
        }
    }
}

fn check_cancel(cancel: &MigrateCancellation) -> Result<()> {
    if cancel.is_cancelled() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

/// Fault-injection pacing used by the remote fault/provenance lane. It is
/// inert unless `BEAVER_MIGRATE_TEST_PACE_MS` is set, and it lets a test cancel
/// or kill a migration deterministically at a batch boundary.
fn pace() {
    if let Ok(value) = std::env::var("BEAVER_MIGRATE_TEST_PACE_MS") {
        if let Ok(millis) = value.parse::<u64>() {
            std::thread::sleep(Duration::from_millis(millis.min(1_000)));
        }
    }
}

/// What a migration did, or what a dry run would do.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MigrationReport {
    pub source: String,
    pub destination: Option<String>,
    pub legacy_version: String,
    pub dry_run: bool,
    pub wal_bytes: Option<u64>,
    pub dicts: BTreeMap<String, u64>,
    pub lists: BTreeMap<String, u64>,
    pub documents: BTreeMap<String, u64>,
    pub vectors: BTreeMap<String, u64>,
    pub copied: BTreeMap<String, u64>,
    pub rebuilt: BTreeMap<String, String>,
    pub dropped: BTreeMap<String, String>,
    pub split_brain: bool,
    pub modern: BTreeMap<String, BTreeMap<String, u64>>,
}

impl MigrationReport {
    pub fn total_rows(&self) -> u64 {
        self.dicts.values().sum::<u64>()
            + self.lists.values().sum::<u64>()
            + self.documents.values().sum::<u64>()
            + self.vectors.values().sum::<u64>()
            + self.copied.values().sum::<u64>()
    }
}

/// Inspect a 1.x archive read-only and report what a migration would do.
///
/// The source is resolved to one canonical path and read inside one SQLite
/// read-only transaction, so the report describes one coherent committed view
/// even while a writer is appending to its WAL. No temporary copy is written.
pub fn plan_migration(source: impl AsRef<Path>) -> Result<MigrationReport> {
    plan_migration_with(source, false)
}

/// Inspect a 1.x archive, optionally under the caller's explicit immutable
/// contract. The flag is never inferred from the file system.
pub fn plan_migration_with(source: impl AsRef<Path>, immutable: bool) -> Result<MigrationReport> {
    let source = Source::open(source.as_ref(), immutable)?;
    let report = inspect(
        &source.connection,
        &source.original,
        None,
        true,
        source.wal_bytes,
    )?;
    source.finish()?;
    Ok(report)
}

/// Write a 2.5 copy of the 1.x archive at `source` to `destination`.
///
/// `destination` must not exist, including as a dangling symlink. The source is
/// read through one private read-only transaction and never written. The output
/// is committed and fsynced in a private staging file in the destination
/// directory, then published without replacing an existing name. On Unix the
/// parent directory is synced after publication. On Windows publication is a
/// same-volume write-through move.
pub fn migrate_database(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
) -> Result<MigrationReport> {
    migrate_database_with(source, destination, false, &MigrateCancellation::new())
}

/// Migration with the explicit immutable-source contract and a cooperative
/// cancellation flag. See [`MigrateCancellation`] for the publish-boundary rule.
pub fn migrate_database_with(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
    immutable: bool,
    cancel: &MigrateCancellation,
) -> Result<MigrationReport> {
    migrate_database_hooked(source, destination, immutable, cancel, &mut || {})
}

/// The implementation behind [`migrate_database_with`], with a test seam that
/// runs after each copied batch. Production passes a no-op.
pub(crate) fn migrate_database_hooked(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
    immutable: bool,
    cancel: &MigrateCancellation,
    on_batch: &mut dyn FnMut(),
) -> Result<MigrationReport> {
    check_cancel(cancel)?;
    let destination = destination.as_ref();
    refuse_existing_destination(destination)?;
    let source = Source::open(source.as_ref(), immutable)?;

    let report = inspect(
        &source.connection,
        &source.original,
        Some(destination),
        false,
        source.wal_bytes,
    )?;
    if report.split_brain {
        let names = table_names(&source.connection)?;
        return Err(split_brain_error(
            &source.original,
            &legacy_tables(&names),
            &report,
        ));
    }
    check_cancel(cancel)?;

    let (publish_path, directory) =
        copy_destination(destination, source.connection.path().map(Path::new))?;
    let staging = tempfile::Builder::new()
        .prefix(".beaver-migrate-")
        .suffix(".db")
        .tempfile_in(&directory)?;
    copy_into(
        &source.connection,
        staging.path(),
        report.clone(),
        cancel,
        on_batch,
    )?;
    source.finish()?;

    // Ordering: commit, set the final mode, flush the staging inode and its
    // metadata, re-check cancellation, then publish.
    set_destination_mode(staging.path())?;
    publish_new_file(staging, &publish_path, &directory, || {
        refuse_sidecars(&publish_path)?;
        check_cancel(cancel)
    })?;
    Ok(report)
}

/// Recover a released 2.0 RC REAL-key list table into a new SQLite file.
/// All other schema and rows are copied from the same committed snapshot.
pub fn recover_real_lists(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<u64> {
    recover_real_lists_with(source, destination, &MigrateCancellation::default())
}

/// Recover a REAL-key list archive with cancellation up to publication.
/// Once publication starts, this returns the completed result or publication error.
pub fn recover_real_lists_with(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
    cancel: &MigrateCancellation,
) -> Result<u64> {
    recover_real_lists_hooked(source.as_ref(), destination.as_ref(), cancel, || {})
}

pub(crate) fn recover_real_lists_hooked(
    source: &Path,
    destination: &Path,
    cancel: &MigrateCancellation,
    snapshot_pinned: impl FnOnce(),
) -> Result<u64> {
    let check = || check_cancel(cancel);
    check()?;
    let canonical = canonical_source(source)?;
    let (destination, _) = copy_destination(destination, Some(&canonical))?;
    let source = Source::open_resolved(source, &canonical, false)?;
    let c = &source.connection;
    let names = table_names(c)?;
    if !legacy_tables(&names).is_empty() {
        return Err(real_refusal(
            "1.x tables present; use the 1.x migration for a pure 1.x archive",
        ));
    }
    let version: i64 = c.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let app_id: i64 = c.pragma_query_value(None, "application_id", |row| row.get(0))?;
    if !matches!(version, 0 | 1) || app_id != 0 {
        return Err(real_refusal("unsupported user_version or application_id"));
    }
    let definition: Option<String> = c
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='__beaver_lists__' AND type='table'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    // This is the CREATE TABLE from the released 2.0 RCs. Restrict destructive
    // reconstruction to this definition, including constraints and collations.
    let normalized = definition
        .unwrap_or_default()
        .split_whitespace()
        .collect::<String>()
        .to_ascii_lowercase();
    if normalized
        != "createtable__beaver_lists__(list_nametextnotnull,item_orderrealnotnull,item_valuetextnotnull,primarykey(list_name,item_order))"
    {
        return Err(real_refusal("expected the released 2.0 RC REAL list table"));
    }

    snapshot_pinned();
    let staged = crate::backup::stage(c, Some(&canonical), &destination, &check)?;
    source.finish()?;
    let mut output = Connection::open(staged.path())?;
    let converted = convert_real_lists(&mut output, cancel)?;
    output.close().map_err(|(_, error)| error)?;
    set_destination_mode(staged.path())?;
    staged.publish(check)?;
    Ok(converted)
}

fn real_refusal(reason: &str) -> Error {
    Error::UnsupportedSchema(format!(
        "__beaver_lists__ recovery: {reason}. Keep the source, make a SQLite backup, \
         export with the original application or inspect the list rows with SQLite, \
         then import the verified lists into a fresh database."
    ))
}

fn convert_real_lists(output: &mut Connection, cancel: &MigrateCancellation) -> Result<u64> {
    check_cancel(cancel)?;
    let tx = output.transaction()?;
    let other_schema = |c: &Connection| -> Result<Vec<(String, String, String)>> {
        let mut stmt = c.prepare(
            "SELECT name, tbl_name, sql FROM sqlite_schema
             WHERE name!='__beaver_lists__' AND sql IS NOT NULL ORDER BY name",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    let before = other_schema(&tx)?;
    let reserved: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema
                       WHERE name='__beaver_recovery_real_lists__' COLLATE NOCASE)",
        [],
        |row| row.get(0),
    )?;
    if reserved {
        return Err(real_refusal("the staging table name is already in use"));
    }
    tx.execute_batch("ALTER TABLE __beaver_lists__ RENAME TO __beaver_recovery_real_lists__")
        .map_err(|error| {
            real_refusal(&format!("cannot safely replace the list table ({error})"))
        })?;
    let mut after = other_schema(&tx)?;
    after.retain(|(name, _, _)| name != "__beaver_recovery_real_lists__");
    if before != after {
        return Err(real_refusal(
            "a view, foreign key, index or trigger depends on the list table",
        ));
    }
    crate::list_schema::initialize(&tx, true)?;
    let count = {
        let mut groups = tx.prepare(
            "SELECT list_name, count(*) FROM __beaver_recovery_real_lists__ GROUP BY list_name",
        )?;
        let mut groups = groups.query([])?;
        let mut read = tx.prepare(
            "SELECT rowid, item_order, item_value FROM __beaver_recovery_real_lists__
             WHERE list_name=? ORDER BY item_order, rowid",
        )?;
        let mut write = tx.prepare(
            "INSERT INTO __beaver_lists__(rowid,list_name,item_order,item_value) VALUES (?1,?2,?3,?4)",
        )?;
        let mut count = 0;
        while let Some(group) = groups.next()? {
            let name: String = group
                .get(0)
                .map_err(|_| real_refusal("invalid list name"))?;
            let size: i64 = group.get(1)?;
            let size = u64::try_from(size).map_err(|_| real_refusal("negative list count"))?;
            let mut rows = read.query([&name])?;
            for key in list_keys::CompactKeys::new(size) {
                check_cancel(cancel)?;
                let row = rows
                    .next()?
                    .ok_or_else(|| real_refusal("list count changed"))?;
                let rowid: i64 = row.get(0)?;
                if !row.get::<_, f64>(1).is_ok_and(f64::is_finite) {
                    return Err(real_refusal(&format!(
                        "invalid REAL position at rowid {rowid}"
                    )));
                }
                let value: String = row
                    .get(2)
                    .map_err(|_| real_refusal(&format!("invalid list value at rowid {rowid}")))?;
                crate::parse_list_json(&value)
                    .map_err(|_| real_refusal(&format!("invalid list JSON at rowid {rowid}")))?;
                write.execute(rusqlite::params![rowid, name, key, value])?;
                count += 1;
            }
        }
        count
    };
    tx.execute_batch("DROP TABLE __beaver_recovery_real_lists__")?;
    tx.commit()?;
    Ok(count)
}

pub(crate) fn publish_new_file(
    staging: tempfile::NamedTempFile,
    destination: &Path,
    directory: &Path,
    before_publish: impl FnOnce() -> Result<()>,
) -> Result<()> {
    sync_staging(staging.path())?;
    before_publish()?;
    publish_staged(staging, destination, directory)
}

#[cfg(windows)]
fn publish_staged(
    staging: tempfile::NamedTempFile,
    destination: &Path,
    _directory: &Path,
) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

    // Close the file handle. TempPath still cleans up if the move fails.
    let staging = staging.into_temp_path();
    let source: Vec<u16> = staging.as_os_str().encode_wide().chain([0]).collect();
    let target: Vec<u16> = destination.as_os_str().encode_wide().chain([0]).collect();
    // Absolute paths on the same volume. Leave replacement and copy fallback disabled.
    if unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        let error = std::io::Error::last_os_error();
        return Err(match error.kind() {
            ErrorKind::AlreadyExists => Error::DestinationExists(display(destination)),
            _ => Error::Io(error),
        });
    }
    Ok(())
}

#[cfg(not(windows))]
fn publish_staged(
    staging: tempfile::NamedTempFile,
    destination: &Path,
    directory: &Path,
) -> Result<()> {
    staging
        .persist_noclobber(destination)
        .map_err(|error| match error.error.kind() {
            ErrorKind::AlreadyExists => Error::DestinationExists(display(destination)),
            _ => Error::Io(error.error),
        })?;
    sync_directory(destination, directory)
}

/// One resolved source: the path the caller named, the canonical path every
/// sidecar and database operation uses, and the read-only connection holding
/// the snapshot transaction.
pub(crate) struct Source {
    original: PathBuf,
    pub(crate) connection: Connection,
    wal_bytes: Option<u64>,
    locked: bool,
}

fn canonical_source(source: &Path) -> Result<PathBuf> {
    let text = source
        .to_str()
        .ok_or_else(|| Error::Invalid("source path is not valid UTF-8".into()))?;
    crate::readable_file(text)
}

impl Source {
    pub(crate) fn open(source: &Path, immutable: bool) -> Result<Self> {
        let canonical = canonical_source(source)?;
        Self::open_resolved(source, &canonical, immutable)
    }

    fn open_resolved(source: &Path, canonical: &Path, immutable: bool) -> Result<Self> {
        let wal = wal_bytes(canonical);
        if immutable {
            let connection = crate::open_sealed(canonical, BUSY_TIMEOUT)?;
            connection.pragma_update(None, "query_only", "ON")?;
            connection.pragma_update(None, "temp_store", "MEMORY")?;
            return Ok(Self {
                original: source.to_path_buf(),
                connection,
                wal_bytes: wal,
                locked: false,
            });
        }
        let connection =
            crate::open_locked(canonical, BUSY_TIMEOUT).map_err(source_unavailable)?;
        connection.pragma_update(None, "query_only", "ON")?;
        connection.pragma_update(None, "temp_store", "MEMORY")?;
        // A deferred transaction begins a read snapshot on the first read.
        // The probe forces SQLite to acquire the shared lock and, if a hot
        // rollback journal is present, to report `SQLITE_READONLY_ROLLBACK`
        // now instead of halfway through the copy.
        connection.execute_batch("BEGIN DEFERRED")?;
        connection
            .query_row("SELECT count(*) FROM sqlite_schema", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(Error::from)
            .map_err(crate::read_only_failure)
            .map_err(source_unavailable)?;
        Ok(Self {
            original: source.to_path_buf(),
            connection,
            wal_bytes: wal,
            locked: true,
        })
    }

    pub(crate) fn finish(&self) -> Result<()> {
        if self.locked {
            self.connection.execute_batch("ROLLBACK")?;
        }
        Ok(())
    }
}

/// Refuse a destination that exists in any form, including a dangling symlink.
/// The check is advisory; the no-clobber link is the authority if another
/// process races us.
pub(crate) fn refuse_existing_destination(destination: &Path) -> Result<()> {
    match std::fs::symlink_metadata(destination) {
        Ok(_) => return Err(Error::DestinationExists(display(destination))),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if destination.as_os_str().is_empty() {
        return Err(Error::Invalid("destination must be a nonempty path".into()));
    }
    Ok(())
}

const SQLITE_SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

pub(crate) fn refuse_sidecars(destination: &Path) -> Result<()> {
    for suffix in SQLITE_SIDECARS {
        refuse_existing_destination(&sidecar(destination, suffix))?;
    }
    Ok(())
}

pub(crate) fn copy_destination(path: &Path, source: Option<&Path>) -> Result<(PathBuf, PathBuf)> {
    let name = path
        .file_name()
        .ok_or_else(|| Error::Invalid("destination must name a new file".into()))?;
    #[cfg(windows)]
    {
        let name = name.to_string_lossy();
        if name.contains([':', '\0']) || name.ends_with(['.', ' ']) {
            return Err(Error::Invalid(
                "destination must be an ordinary Windows filename".into(),
            ));
        }
    }
    let directory = parent_directory(path).canonicalize()?;
    let destination = directory.join(name);
    refuse_existing_destination(&destination)?;
    refuse_sidecars(&destination)?;

    if let Some(source) = source.filter(|path| !path.as_os_str().is_empty())
        && let Some(source_name) = source.file_name()
        && same_path_spelling(&parent_directory(source).canonicalize()?, &directory)?
    {
        // Canonicalize the directories because a reserved sidecar may be absent.
        let source_name = Path::new(source_name);
        let name = Path::new(name);
        for suffix in SQLITE_SIDECARS {
            if same_path_spelling(name, &sidecar(source_name, suffix))? {
                return Err(Error::Invalid(
                    "destination is a source SQLite sidecar".into(),
                ));
            }
        }
        // SQLite uses -mjHHHHHH9HH for multi-database rollback commits.
        if let Some(name) = name.to_str()
            && let Some(digits) = name.get(name.len().saturating_sub(9)..)
            && digits.len() == 9
            && digits.as_bytes()[6] == b'9'
            && digits.as_bytes().iter().all(u8::is_ascii_hexdigit)
            && same_path_spelling(
                Path::new(&name[..name.len() - 9]),
                &sidecar(source_name, "-mj"),
            )?
        {
            return Err(Error::Invalid(
                "destination is a source SQLite super-journal".into(),
            ));
        }
    }
    Ok((destination, directory))
}

fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

#[cfg(windows)]
fn same_path_spelling(left: &Path, right: &Path) -> Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};

    // Reserve variants even in directories with case sensitivity enabled.
    let left: Vec<u16> = left.as_os_str().encode_wide().collect();
    let right: Vec<u16> = right.as_os_str().encode_wide().collect();
    // Windows paths are bounded well below i32::MAX UTF-16 code units.
    match unsafe {
        CompareStringOrdinal(
            left.as_ptr(),
            left.len() as i32,
            right.as_ptr(),
            right.len() as i32,
            1,
        )
    } {
        0 => Err(std::io::Error::last_os_error().into()),
        result => Ok(result == CSTR_EQUAL),
    }
}

#[cfg(not(windows))]
fn same_path_spelling(left: &Path, right: &Path) -> Result<bool> {
    Ok(left == right)
}

pub(crate) fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

/// The explicit immutable contract: the caller asserts that no writer exists
/// now or ever. Even then a `-journal` or a nonempty `-wal` contradicts the
/// assertion, so it is refused rather than silently read through `immutable=1`.
pub(crate) fn verify_immutable_contract(source: &Path) -> Result<()> {
    let journal = sidecar(source, "-journal");
    match std::fs::symlink_metadata(&journal) {
        Ok(_) => {
            return Err(Error::HotJournal(format!(
                "{} exists; recover the source with a writable SQLite open before using sealed mode",
                journal.display()
            )));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let wal = sidecar(source, "-wal");
    match std::fs::symlink_metadata(wal) {
        Ok(metadata) if metadata.is_file() && metadata.len() == 0 => {}
        Ok(_) => return Err(Error::ReadOnlyUnavailable(
            "a nonempty or unusable -wal sidecar precludes a sealed read; checkpoint the source or use a locked read".into(),
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn source_unavailable(error: Error) -> Error {
    match error {
        Error::ReadOnlyUnavailable(detail) => Error::ReadOnlyUnavailable(format!(
            "cannot take SQLite's shared read snapshot: {detail}. Move the database and \
             its -wal/-shm/-journal sidecars to a writable directory and retry, checkpoint \
             the source with a writable open first, or copy a consistent snapshot with \
             SQLite's backup API. A migration never infers immutability from permission \
             bits, a symlink's location or sidecar sizes; pass immutable=True only when \
             you can guarantee that no process will ever write the source."
        )),
        other => other,
    }
}

/// Flush the staging inode before its name becomes visible.
fn sync_staging(path: &Path) -> Result<()> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?
        .sync_all()?;
    Ok(())
}

/// Set the published file to what `open(..., 0666)` would have produced under
/// the caller's umask, matching installed 2.5 instead of tempfile's private
/// 0600.
#[cfg(unix)]
fn set_destination_mode(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = 0o666 & !current_umask();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_destination_mode(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
pub(crate) fn current_umask() -> u32 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                line.strip_prefix("Umask:")
                    .and_then(|value| u32::from_str_radix(value.trim(), 8).ok())
            })
        })
        .unwrap_or(0o022)
}

/// Flush the directory entry after the no-clobber link. The destination is
/// already complete and visible if this fails; the typed error says so and
/// tells the caller not to delete or overwrite it blindly.
#[cfg(not(windows))]
fn sync_directory(destination: &Path, directory: &Path) -> Result<()> {
    match std::fs::File::open(directory).and_then(|handle| handle.sync_all()) {
        Ok(()) => Ok(()),
        Err(error) => Err(Error::PublishedNotDurable(format!(
            "destination {} was published and is complete, but syncing its directory {} \
             failed: {error}. The name may not survive a crash. Do not remove or overwrite \
             the destination blindly: verify it with a writable open or integrity_check, \
             then fsync {} with OS tools or retry the copy to a new destination. There is \
             no API that retries only the directory sync.",
            display(destination),
            display(directory),
            display(directory)
        ))),
    }
}

fn inspect(
    connection: &Connection,
    source: &Path,
    destination: Option<&Path>,
    dry_run: bool,
    wal_bytes: Option<u64>,
) -> Result<MigrationReport> {
    let names = table_names(connection)?;
    let legacy = legacy_tables(&names);
    if legacy.is_empty() {
        return Err(Error::LegacySchema(format!(
            "Database {} has no beaver 1.x tables; there is nothing to migrate. \
             If it is already a 2.x database, open it directly.",
            display(source)
        )));
    }
    // `beaver_dicts` and `beaver_lists` are the 1.x anchors: every genuine
    // archive has them and 2.5's migrator reads them unconditionally. A file
    // with only some legacy tables is a partial archive; refusing it with a
    // typed error is unambiguous, unlike 2.5's raw `no such table` failure.
    for required in ["beaver_dicts", "beaver_lists"] {
        if !names.contains(required) {
            return Err(Error::UnsupportedSchema(format!(
                "Database {} has legacy 1.x tables but is missing {required}; a complete \
                 1.x archive always has it. Refusing to migrate a partial archive.",
                display(source)
            )));
        }
    }
    let modern = modern_tables(&names);
    let mut report = MigrationReport {
        source: display(source),
        destination: destination.map(display),
        legacy_version: legacy_version(connection)?,
        dry_run,
        wal_bytes,
        dicts: BTreeMap::new(),
        lists: BTreeMap::new(),
        documents: BTreeMap::new(),
        vectors: BTreeMap::new(),
        copied: BTreeMap::new(),
        rebuilt: BTreeMap::new(),
        dropped: BTreeMap::new(),
        split_brain: !modern.is_empty(),
        modern: BTreeMap::new(),
    };
    validate_legacy_shape(connection, &names)?;
    if !modern.is_empty() {
        report.modern = modern_side(connection, &modern)?;
    }

    if names.contains("beaver_dicts") {
        for (name, count) in grouped_counts(connection, "beaver_dicts", "dict_name", true)? {
            report.dicts.insert(name, count);
        }
    }
    if names.contains("beaver_lists") {
        for (name, count) in grouped_counts(connection, "beaver_lists", "list_name", false)? {
            report.lists.insert(name, count);
        }
    }
    if names.contains("beaver_collections") {
        for (name, docs, vectors) in collection_counts(connection)? {
            if docs > 0 {
                report.documents.insert(name.clone(), docs);
            }
            if vectors > 0 {
                report.vectors.insert(name, vectors);
            }
        }
    }
    for (legacy_table, _, _) in STRAIGHT_COPY {
        if names.contains(legacy_table) {
            let count = count(connection, legacy_table)?;
            if count > 0 {
                report.copied.insert(legacy_table.to_string(), count);
            }
        }
    }
    for (table, why) in REBUILT {
        if names.contains(table) {
            report.rebuilt.insert(table.to_string(), why.to_string());
        }
    }
    for (table, why) in DROPPED {
        if names.contains(table) {
            let count = count(connection, table)?;
            report
                .dropped
                .insert(table.to_string(), format!("{why} ({count} rows)"));
        }
    }
    Ok(report)
}

fn split_brain_error(source: &Path, legacy: &[String], report: &MigrationReport) -> Error {
    let modern: Vec<String> = report.modern.keys().cloned().collect();
    Error::LegacySchema(format!(
        "Database {} is SPLIT-BRAIN: it holds both a beaver 1.x dataset and a \
         beaver 2.x dataset side by side.\n  legacy tables: {}\n  2.x stores: {}\n\
         Automatic migration is refused. The two datasets are disjoint and \
         reconciling them means deciding which writes win — an \
         application-level judgement this tool must not make silently. Run \
         `plan_migration` to see row counts on both sides, then dump and merge \
         them deliberately. See docs/migration-1x-to-2x.md.",
        display(source),
        legacy.join(", "),
        modern.join(", ")
    ))
}

pub(crate) fn table_names(connection: &Connection) -> Result<BTreeSet<String>> {
    let mut statement =
        connection.prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")?;
    let names = statement.query_map([], |row| row.get::<_, String>(0))?;
    Ok(names.collect::<rusqlite::Result<BTreeSet<_>>>()?)
}

pub(crate) fn legacy_tables(names: &BTreeSet<String>) -> Vec<String> {
    names
        .iter()
        .filter(|name| LEGACY_1X_TABLES.contains(&name.as_str()))
        .cloned()
        .collect()
}

pub(crate) fn modern_tables(names: &BTreeSet<String>) -> Vec<String> {
    names
        .iter()
        .filter(|name| name.starts_with("__beaver_") && name.ends_with("__"))
        .cloned()
        .collect()
}

fn count(connection: &Connection, table: &str) -> Result<u64> {
    let sql = format!("SELECT COUNT(*) FROM \"{table}\"");
    let value: i64 = connection.query_row(&sql, [], |row| row.get(0))?;
    Ok(value.max(0) as u64)
}

fn grouped_counts(
    connection: &Connection,
    table: &str,
    column: &str,
    skip_metadata: bool,
) -> Result<Vec<(String, u64)>> {
    let filter = if skip_metadata {
        " WHERE dict_name != '__metadata__'"
    } else {
        ""
    };
    let sql = format!(
        "SELECT \"{column}\", COUNT(*) FROM \"{table}\"{filter} \
         GROUP BY \"{column}\" ORDER BY \"{column}\""
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?.max(0) as u64,
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn collection_counts(connection: &Connection) -> Result<Vec<(String, u64, u64)>> {
    let mut statement = connection.prepare(
        "SELECT collection, COUNT(metadata), COUNT(item_vector) \
         FROM beaver_collections GROUP BY collection ORDER BY collection",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?.max(0) as u64,
            row.get::<_, i64>(2)?.max(0) as u64,
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(crate) fn legacy_version(connection: &Connection) -> Result<String> {
    let value: Option<String> = connection
        .query_row(
            "SELECT value FROM beaver_dicts \
             WHERE dict_name = '__metadata__' AND key = 'version'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(value) = value else {
        return Ok("unknown".into());
    };
    Ok(serde_json::from_str::<String>(&value).unwrap_or(value))
}

fn modern_side(
    connection: &Connection,
    modern: &[String],
) -> Result<BTreeMap<String, BTreeMap<String, u64>>> {
    let mut side: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    for (kind, table, column) in MODERN_STORES {
        if !modern.iter().any(|name| name == table) {
            continue;
        }
        let sql = format!(
            "SELECT \"{column}\", COUNT(*) FROM \"{table}\" \
             GROUP BY \"{column}\" ORDER BY \"{column}\""
        );
        let mut statement = match connection.prepare(&sql) {
            Ok(statement) => statement,
            Err(_) => continue,
        };
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?.max(0) as u64,
            ))
        });
        let Ok(rows) = rows else { continue };
        let mut stores = BTreeMap::new();
        for row in rows {
            let Ok((name, count)) = row else { continue };
            stores.insert(name, count);
        }
        if !stores.is_empty() {
            side.insert(kind.to_string(), stores);
        }
    }
    let accounted: BTreeSet<&str> = MODERN_STORES.iter().map(|(_, table, _)| *table).collect();
    let mut other = BTreeMap::new();
    for table in modern {
        if accounted.contains(table.as_str()) {
            continue;
        }
        let count = count(connection, table)?;
        if count > 0 {
            other.insert(table.clone(), count);
        }
    }
    if !other.is_empty() {
        side.insert("other tables".into(), other);
    }
    Ok(side)
}

/// Create the 2.5 schema in `path` and copy every supported row. The database
/// is written in one transaction; any error rolls it back and the private
/// staging file is discarded by its owner. `on_batch` is a test seam that runs
/// after each committed batch; production passes a no-op.
pub(crate) fn copy_into(
    source: &Connection,
    path: &Path,
    report: MigrationReport,
    cancel: &MigrateCancellation,
    on_batch: &mut dyn FnMut(),
) -> Result<()> {
    let mut output = Connection::open(path)?;
    output.busy_timeout(BUSY_TIMEOUT)?;
    output.execute_batch(
        "PRAGMA journal_mode = MEMORY;
         PRAGMA synchronous = OFF;
         PRAGMA temp_store = MEMORY;",
    )?;
    create_25_schema(&output)?;
    {
        let transaction = output.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if table_exists(source, "beaver_dicts")? {
            copy_dicts(source, &transaction, cancel, on_batch)?;
        }
        if table_exists(source, "beaver_lists")? {
            copy_lists(source, &transaction, cancel, on_batch)?;
        }
        copy_straight(source, &transaction, &report, cancel, on_batch)?;
        if table_exists(source, "beaver_collections")? {
            copy_collections(source, &transaction, cancel, on_batch)?;
        }
        check_cancel(cancel)?;
        transaction.pragma_update(None, "user_version", 1)?;
        transaction.commit()?;
    }
    Ok(())
}

pub(crate) fn create_25_schema(connection: &Connection) -> Result<()> {
    Ok(connection.execute_batch(SCHEMA_25)?)
}

const SCHEMA_25: &str = r#"
CREATE TABLE __beaver_blobs__ (
    store_name TEXT NOT NULL,
    key TEXT NOT NULL,
    data BLOB NOT NULL,
    metadata TEXT,
    PRIMARY KEY (store_name, key)
);
CREATE TABLE __beaver_manager_versions__ (
    namespace TEXT PRIMARY KEY,
    version INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE __beaver_dicts__ (
    dict_name TEXT NOT NULL,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    expires_at REAL,
    PRIMARY KEY (dict_name, key)
);
CREATE TABLE __beaver_lists__ (
    list_name TEXT NOT NULL,
    item_order TEXT NOT NULL,
    item_value TEXT NOT NULL,
    PRIMARY KEY (list_name, item_order)
);
CREATE TABLE __beaver_lock_waiters__ (
    lock_name TEXT NOT NULL,
    waiter_id TEXT NOT NULL,
    requested_at REAL NOT NULL,
    expires_at REAL NOT NULL,
    PRIMARY KEY (lock_name, requested_at)
);
CREATE INDEX idx_lock_expires ON __beaver_lock_waiters__ (lock_name, expires_at);
CREATE INDEX idx_lock_waiter_id ON __beaver_lock_waiters__ (lock_name, waiter_id);
CREATE TABLE __beaver_logs__ (
    log_name TEXT NOT NULL,
    timestamp REAL NOT NULL,
    data TEXT NOT NULL,
    PRIMARY KEY (log_name, timestamp)
);
CREATE INDEX idx_logs_timestamp ON __beaver_logs__ (log_name, timestamp);
CREATE TABLE __beaver_field_index__ (
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    item_key TEXT NOT NULL,
    field TEXT NOT NULL,
    value TEXT,
    value_num REAL,
    PRIMARY KEY (kind, name, item_key, field)
);
CREATE INDEX idx_field_lookup ON __beaver_field_index__ (kind, name, field, value);
CREATE INDEX idx_field_lookup_num ON __beaver_field_index__ (kind, name, field, value_num);
CREATE TABLE __beaver_field_index_manifest__ (
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    field TEXT NOT NULL,
    complete INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (kind, name, field)
);
CREATE TABLE __beaver_priority_queues__ (
    queue_name TEXT NOT NULL,
    priority REAL NOT NULL,
    timestamp REAL NOT NULL,
    data TEXT NOT NULL
);
CREATE INDEX idx_priority_queue_order ON __beaver_priority_queues__ (queue_name, priority ASC, timestamp ASC);
CREATE TABLE __beaver_pubsub_log__ (
    timestamp REAL PRIMARY KEY,
    channel_name TEXT NOT NULL,
    message_payload TEXT NOT NULL
);
CREATE INDEX idx_pubsub_channel_timestamp ON __beaver_pubsub_log__ (channel_name, timestamp);
CREATE TABLE __beaver_sketches__ (
    name TEXT PRIMARY KEY,
    type TEXT NOT NULL,
    capacity INTEGER NOT NULL,
    error_rate REAL NOT NULL,
    data BLOB NOT NULL
);
CREATE TABLE __beaver_documents__ (
    collection TEXT NOT NULL,
    item_id TEXT NOT NULL,
    data TEXT NOT NULL,
    PRIMARY KEY (collection, item_id)
);
CREATE VIRTUAL TABLE __beaver_fts_index__ USING fts5(
    collection,
    item_id,
    field_path,
    field_content,
    tokenize = 'porter'
);
CREATE TABLE __beaver_trigrams__ (
    collection TEXT NOT NULL,
    item_id TEXT NOT NULL,
    trigram TEXT NOT NULL,
    PRIMARY KEY (collection, item_id, trigram)
);
CREATE INDEX idx_trigram_lookup ON __beaver_trigrams__ (collection, trigram);
CREATE TABLE __beaver_edges__ (
    collection TEXT NOT NULL,
    source_item_id TEXT NOT NULL,
    target_item_id TEXT NOT NULL,
    label TEXT NOT NULL,
    metadata TEXT,
    PRIMARY KEY (collection, source_item_id, target_item_id, label)
);
CREATE INDEX idx_edges_target ON __beaver_edges__ (collection, target_item_id);
CREATE TABLE __beaver_vectors__ (
    collection TEXT NOT NULL,
    item_id TEXT NOT NULL,
    vector BLOB NOT NULL,
    metadata TEXT,
    PRIMARY KEY (collection, item_id)
);
CREATE TABLE __beaver_lsh_config__ (
    collection TEXT PRIMARY KEY,
    hyperplanes BLOB NOT NULL
);
CREATE TABLE __beaver_lsh_index__ (
    collection TEXT NOT NULL,
    bucket_id INTEGER NOT NULL,
    item_id TEXT NOT NULL,
    PRIMARY KEY (collection, bucket_id, item_id)
);
CREATE INDEX idx_lsh_lookup ON __beaver_lsh_index__ (collection, bucket_id);
"#;

fn copy_dicts(
    source: &Connection,
    output: &rusqlite::Transaction<'_>,
    cancel: &MigrateCancellation,
    on_batch: &mut dyn FnMut(),
) -> Result<()> {
    let mut read = source.prepare(
        "SELECT dict_name, key, value, expires_at FROM beaver_dicts \
         WHERE dict_name != '__metadata__'",
    )?;
    let mut rows = read.query([])?;
    loop {
        check_cancel(cancel)?;
        let mut batch = Vec::with_capacity(BATCH);
        while batch.len() < BATCH {
            let Some(row) = rows.next()? else { break };
            batch.push((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<f64>>(3)?,
            ));
        }
        if batch.is_empty() {
            break;
        }
        let mut insert = output.prepare(
            "INSERT INTO __beaver_dicts__ (dict_name, key, value, expires_at) \
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for row in batch {
            insert.execute(rusqlite::params![row.0, row.1, row.2, row.3])?;
        }
        drop(insert);
        on_batch();
        std::thread::yield_now();
        pace();
    }
    Ok(())
}

fn copy_lists(
    source: &Connection,
    output: &rusqlite::Transaction<'_>,
    cancel: &MigrateCancellation,
    on_batch: &mut dyn FnMut(),
) -> Result<()> {
    let names: Vec<String> = {
        let mut statement =
            source.prepare("SELECT DISTINCT list_name FROM beaver_lists ORDER BY list_name")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for name in names {
        // The source is held in one read transaction, so this count and the
        // row stream below describe the same committed snapshot.
        let count: i64 = source.query_row(
            "SELECT count(*) FROM beaver_lists WHERE list_name = ?1",
            [name.as_str()],
            |row| row.get(0),
        )?;
        let count = u64::try_from(count)
            .map_err(|_| Error::Invalid("legacy list row count is negative".into()))?;
        let mut keys = list_keys::CompactKeys::new(count);
        let mut read = source.prepare(
            "SELECT item_value FROM beaver_lists WHERE list_name = ?1 ORDER BY item_order",
        )?;
        let mut rows = read.query([name.as_str()])?;
        let mut insert = output.prepare(
            "INSERT INTO __beaver_lists__ (list_name, item_order, item_value) \
             VALUES (?1, ?2, ?3)",
        )?;
        loop {
            check_cancel(cancel)?;
            let mut batch: Vec<(String, String)> = Vec::with_capacity(BATCH);
            while batch.len() < BATCH {
                let Some(row) = rows.next()? else { break };
                let value: String = row.get(0)?;
                // `count` and the stream share one snapshot, so the iterator
                // cannot run dry before the rows do.
                let key = keys
                    .next()
                    .ok_or_else(|| Error::Invalid("legacy list count changed".into()))?;
                batch.push((key, value));
            }
            if batch.is_empty() {
                break;
            }
            for (key, value) in batch {
                insert.execute(rusqlite::params![&name, key, value])?;
            }
            on_batch();
            std::thread::yield_now();
            pace();
        }
    }
    Ok(())
}

fn copy_straight(
    source: &Connection,
    output: &rusqlite::Transaction<'_>,
    report: &MigrationReport,
    cancel: &MigrateCancellation,
    on_batch: &mut dyn FnMut(),
) -> Result<()> {
    for (legacy, modern, columns) in STRAIGHT_COPY {
        if !report.copied.contains_key(legacy) {
            continue;
        }
        let column_list = columns.join(", ");
        let placeholders = (1..=columns.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let select = format!("SELECT {column_list} FROM {legacy}");
        let insert = format!("INSERT INTO {modern} ({column_list}) VALUES ({placeholders})");
        let mut read = source.prepare(&select)?;
        let mut rows = read.query([])?;
        let mut write = output.prepare(&insert)?;
        loop {
            check_cancel(cancel)?;
            let mut batch = Vec::with_capacity(BATCH);
            while batch.len() < BATCH {
                let Some(row) = rows.next()? else { break };
                let mut values = Vec::with_capacity(columns.len());
                for index in 0..columns.len() {
                    values.push(row.get::<_, Value>(index)?);
                }
                batch.push(values);
            }
            if batch.is_empty() {
                break;
            }
            for values in batch {
                write.execute(rusqlite::params_from_iter(values))?;
            }
            on_batch();
            std::thread::yield_now();
            pace();
        }
    }
    Ok(())
}

fn copy_collections(
    source: &Connection,
    output: &rusqlite::Transaction<'_>,
    cancel: &MigrateCancellation,
    on_batch: &mut dyn FnMut(),
) -> Result<()> {
    let fuzzy = fuzzy_collections(source)?;
    let mut read = source
        .prepare("SELECT collection, item_id, metadata, item_vector FROM beaver_collections")?;
    let mut rows = read.query([])?;
    loop {
        check_cancel(cancel)?;
        let mut batch = Vec::with_capacity(BATCH);
        while batch.len() < BATCH {
            let Some(row) = rows.next()? else { break };
            batch.push((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<Vec<u8>>>(3)?,
            ));
        }
        if batch.is_empty() {
            break;
        }
        let mut docs = Vec::new();
        let mut fts = Vec::new();
        let mut trigrams = BTreeSet::new();
        let mut vectors = Vec::new();
        for (collection, item_id, metadata, vector) in batch {
            if let Some(text) = metadata.as_ref() {
                docs.push((collection.clone(), item_id.clone(), text.clone()));
                if let Ok(body) = serde_json::from_str::<Json>(text) {
                    let mut flat = Vec::new();
                    flatten(&body, "", &mut flat);
                    for (path, content) in flat.iter().filter(|(_, value)| !value.trim().is_empty())
                    {
                        fts.push((
                            collection.clone(),
                            item_id.clone(),
                            path.clone(),
                            content.clone(),
                        ));
                    }
                    if fuzzy.contains(&collection) {
                        let full = flat
                            .iter()
                            .filter(|(_, value)| !value.trim().is_empty())
                            .map(|(_, content)| content.as_str())
                            .collect::<Vec<_>>()
                            .join(" ")
                            .to_lowercase();
                        for trigram in trigrams_of(&full) {
                            trigrams.insert((collection.clone(), item_id.clone(), trigram));
                        }
                    }
                }
            }
            if let Some(vector) = vector {
                vectors.push((collection, item_id, vector, metadata));
            }
        }
        if !docs.is_empty() {
            let mut insert = output.prepare(
                "INSERT OR REPLACE INTO __beaver_documents__ (collection, item_id, data) \
                 VALUES (?1, ?2, ?3)",
            )?;
            for row in docs {
                insert.execute(rusqlite::params![row.0, row.1, row.2])?;
            }
        }
        if !fts.is_empty() {
            let mut insert = output.prepare(
                "INSERT INTO __beaver_fts_index__ (collection, item_id, field_path, field_content) \
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for row in fts {
                insert.execute(rusqlite::params![row.0, row.1, row.2, row.3])?;
            }
        }
        if !trigrams.is_empty() {
            let mut insert = output.prepare(
                "INSERT OR IGNORE INTO __beaver_trigrams__ (collection, item_id, trigram) \
                 VALUES (?1, ?2, ?3)",
            )?;
            for row in trigrams {
                insert.execute(rusqlite::params![row.0, row.1, row.2])?;
            }
        }
        if !vectors.is_empty() {
            let mut insert = output.prepare(
                "INSERT OR REPLACE INTO __beaver_vectors__ \
                 (collection, item_id, vector, metadata) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for row in vectors {
                insert.execute(rusqlite::params![row.0, row.1, row.2, row.3])?;
            }
        }
        on_batch();
        std::thread::yield_now();
        pace();
    }
    Ok(())
}

fn fuzzy_collections(source: &Connection) -> Result<BTreeSet<String>> {
    let exists: bool = source.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='beaver_trigrams')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(BTreeSet::new());
    }
    let mut statement = source.prepare("SELECT DISTINCT collection FROM beaver_trigrams")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<BTreeSet<_>>>()?)
}

pub(crate) fn table_exists(connection: &Connection, table: &str) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )?)
}

fn validate_legacy_shape(connection: &Connection, names: &BTreeSet<String>) -> Result<()> {
    for (table, columns) in [
        (
            "beaver_dicts",
            &["dict_name", "key", "value", "expires_at"][..],
        ),
        (
            "beaver_lists",
            &["list_name", "item_order", "item_value"][..],
        ),
        (
            "beaver_collections",
            &["collection", "item_id", "item_vector", "metadata"][..],
        ),
    ] {
        if names.contains(table) {
            validate_columns(connection, table, columns)?;
        }
    }
    for (legacy, _, columns) in STRAIGHT_COPY {
        if names.contains(legacy) {
            validate_columns(connection, legacy, columns)?;
        }
    }
    Ok(())
}

fn validate_columns(connection: &Connection, table: &str, expected: &[&str]) -> Result<()> {
    let sql = format!("PRAGMA table_xinfo(\"{table}\")");
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
    let actual = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    if actual.len() != expected.len()
        || actual
            .iter()
            .zip(expected)
            .any(|(actual, expected)| actual.as_str() != *expected)
    {
        return Err(Error::UnsupportedSchema(format!(
            "1.x table {table} has columns {actual:?}; expected {expected:?}"
        )));
    }
    Ok(())
}

/// The 1.x flattening rule: object keys join with a dot, arrays keep their
/// parent path, and only string leaves are indexed.
pub(crate) fn flatten(value: &Json, parent: &str, out: &mut Vec<(String, String)>) {
    match value {
        Json::Object(map) => {
            for (key, child) in map {
                let path = if parent.is_empty() {
                    key.clone()
                } else {
                    format!("{parent}.{key}")
                };
                flatten(child, &path, out);
            }
        }
        Json::Array(items) => {
            for item in items {
                match item {
                    Json::Object(_) | Json::Array(_) => flatten(item, parent, out),
                    Json::String(text) => out.push((parent.to_string(), text.clone())),
                    _ => {}
                }
            }
        }
        Json::String(text) => out.push((parent.to_string(), text.clone())),
        _ => {}
    }
}

/// The 1.x trigram rule: lower-case the joined field text and take every
/// three-code-point window.
pub(crate) fn trigrams_of(text: &str) -> BTreeSet<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = BTreeSet::new();
    if chars.len() < 3 {
        return out;
    }
    for index in 0..=chars.len() - 3 {
        out.insert(chars[index..index + 3].iter().copied().collect());
    }
    out
}

pub(crate) fn wal_bytes(source: &Path) -> Option<u64> {
    std::fs::metadata(sidecar(source, "-wal"))
        .ok()
        .map(|metadata| metadata.len())
}

fn display(path: &Path) -> String {
    path.display().to_string()
}
