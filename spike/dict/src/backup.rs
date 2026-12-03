//! SQLite file maintenance. Copy pages so the schema and every persisted
//! modality, including private and application tables, travel together.

use crate::migrate::{Source, copy_destination, publish_new_file, refuse_sidecars};
use crate::{Database, Error, MigrateCancellation, Result, check_cancel, read_only_failure};
use rusqlite::Connection;
use rusqlite::backup::{Backup, StepResult};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// SQLite's WAL checkpoint modes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CheckpointMode {
    #[default]
    Passive,
    Full,
    Restart,
    Truncate,
}

/// SQLite's checkpoint response. Frame counts are -1 when there is no WAL.
/// A passive checkpoint can leave work pending even when `busy` is false.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointResult {
    pub busy: bool,
    pub log_frames: i64,
    pub checkpointed_frames: i64,
}

impl Database {
    /// Copy the committed database, including an in-memory database, to a new
    /// private file. The handle is leased for the copy. Release any session on
    /// this handle before awaiting it. Other WAL connections can keep writing.
    pub async fn backup(&self, destination: impl Into<PathBuf>) -> Result<()> {
        self.backup_with(destination, &MigrateCancellation::new())
            .await
    }

    /// Backup with cooperative cancellation. Once publication starts, it wins
    /// over cancellation. Keep awaiting to observe that outcome.
    pub async fn backup_with(
        &self,
        destination: impl Into<PathBuf>,
        cancel: &MigrateCancellation,
    ) -> Result<()> {
        let destination = destination.into();
        check_requested(cancel)?;
        let worker_cancel = cancel.clone();
        let admitted = std::sync::Arc::new(AtomicBool::new(false));
        let worker_admitted = admitted.clone();
        let copy = self.operate(false, move |source, abandoned| {
            if worker_admitted.swap(true, Ordering::AcqRel) {
                return Err(Error::Cancelled);
            }
            let check = || {
                check_cancel(abandoned)?;
                check_requested(&worker_cancel)
            };
            check()?;
            let source_path = source
                .path()
                .filter(|path| !path.is_empty())
                .map(PathBuf::from);
            if let Some(path) = &source_path {
                require_single_link(path)?;
            }
            let staged = {
                let snapshot = source.transaction()?;
                pin_snapshot(&snapshot)?;
                let staged = stage(&snapshot, source_path.as_deref(), &destination, &check)?;
                snapshot.rollback()?;
                staged
            };
            staged.publish(|| {
                if let Some(path) = &source_path {
                    require_single_link(path)?;
                }
                check()
            })
        });
        // Cancellation can win while waiting for the lease or a blocking
        // thread. Once the worker takes ownership, await cleanup/publication
        // and propagate its result, including a failed directory sync.
        futures_lite::future::race(copy, async {
            cancel.cancelled().await;
            if admitted.swap(true, Ordering::AcqRel) {
                std::future::pending().await
            } else {
                Err(Error::Cancelled)
            }
        })
        .await
    }

    /// Checkpoint the main database and report SQLite's busy and frame counts.
    /// Release any session on this handle before awaiting it. Writers can
    /// commit again as soon as the checkpoint releases its locks.
    pub async fn checkpoint(&self, mode: CheckpointMode) -> Result<CheckpointResult> {
        if self.read_only() {
            return Err(Error::ReadOnly);
        }
        let sql = match mode {
            CheckpointMode::Passive => "PRAGMA main.wal_checkpoint(PASSIVE)",
            CheckpointMode::Full => "PRAGMA main.wal_checkpoint(FULL)",
            CheckpointMode::Restart => "PRAGMA main.wal_checkpoint(RESTART)",
            CheckpointMode::Truncate => "PRAGMA main.wal_checkpoint(TRUNCATE)",
        };
        let timeout = self.timeout.or(Some(std::time::Duration::from_secs(5)));
        self.acquire(None, timeout, move |mut lease, wait| {
            wait.run(|| {
                let connection = lease.connection();
                // Initialize the pager before asking SQLite for WAL statistics.
                pin_snapshot(connection)?;
                Ok(connection.query_row(sql, [], |row| {
                    Ok(CheckpointResult {
                        busy: row.get::<_, i64>(0)? != 0,
                        log_frames: row.get(1)?,
                        checkpointed_frames: row.get(2)?,
                    })
                })?)
            })
        })
        .await
    }
}

/// Restore any valid SQLite source to a new file using SQLite's read locks.
/// All committed tables and on-disk formats are copied verbatim.
pub fn restore_database(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<()> {
    restore_database_with(source, destination, false, &MigrateCancellation::new())
}

/// Restore with cancellation and an optional explicit sealed-source contract.
/// A sealed source must remain writer-free and have no hot journal or WAL data.
pub fn restore_database_with(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
    sealed: bool,
    cancel: &MigrateCancellation,
) -> Result<()> {
    let check = || check_requested(cancel);
    check()?;
    let source = Source::open(source.as_ref(), sealed)?;
    let staged = stage(
        &source.connection,
        source.connection.path().map(Path::new),
        destination.as_ref(),
        &check,
    )?;
    source.finish()?;
    staged.publish(check)
}

pub(crate) fn check_existing_source(path: &str) -> Result<()> {
    let path = if let Some(uri) = path.strip_prefix("file:") {
        // Check the pathname that SQLite will actually open. An encoded name,
        // URI authority or custom VFS can change how SQLite resolves it.
        let (filename, query) = uri.split_once('?').unwrap_or((uri, ""));
        if uri.contains(['%', '#'])
            || filename.starts_with("//")
            || query.split('&').any(|part| part.starts_with("vfs="))
        {
            return Err(Error::AmbiguousSource(
                "pass a filesystem path instead of a SQLite URI with an encoding, authority or custom VFS".into(),
            ));
        }
        filename
    } else {
        path
    };
    if path == ":memory:" {
        return Ok(());
    }
    match std::fs::canonicalize(path) {
        Ok(file) => require_single_link(&file),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// SQLite locates WAL and rollback journals by pathname. A hard-linked
/// database can have a live journal beside a different name for the inode.
pub(crate) fn require_single_link(file: &Path) -> Result<()> {
    #[cfg(unix)]
    let links = {
        use std::os::unix::fs::MetadataExt;
        Some(std::fs::metadata(file)?.nlink())
    };
    #[cfg(windows)]
    let links = {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let handle = std::fs::File::open(file)?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // The file handle stays live for the call and info is writable.
        if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Some(u64::from(info.nNumberOfLinks))
    };
    #[cfg(not(any(unix, windows)))]
    let links: Option<u64> = None;

    match links {
        Some(1) => Ok(()),
        Some(count) => Err(Error::AmbiguousSource(format!(
            "{} reports {count} hard links; use a single-link database with its original sidecars",
            file.display()
        ))),
        None => Err(Error::AmbiguousSource(format!(
            "hard-link count is unavailable for {} on this platform",
            file.display()
        ))),
    }
}

fn check_requested(cancel: &MigrateCancellation) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    Ok(())
}

fn pin_snapshot(source: &Connection) -> Result<()> {
    source
        .query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))
        .map_err(Error::from)
        .map_err(read_only_failure)
}

pub(crate) struct StagedBackup {
    file: tempfile::NamedTempFile,
    destination: PathBuf,
    directory: PathBuf,
    // Clean up any SQLite sidecars here on error, in addition to the file.
    _scratch: tempfile::TempDir,
}

impl StagedBackup {
    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    pub(crate) fn publish(self, check: impl FnOnce() -> Result<()>) -> Result<()> {
        publish_new_file(self.file, &self.destination, &self.directory, || {
            refuse_sidecars(&self.destination)?;
            check()
        })
    }
}

pub(crate) fn stage(
    source: &Connection,
    source_path: Option<&Path>,
    destination: &Path,
    check: &impl Fn() -> Result<()>,
) -> Result<StagedBackup> {
    let (destination, directory) = copy_destination(destination, source_path)?;

    let scratch = tempfile::Builder::new()
        .prefix(".beaver-backup-")
        .tempdir_in(&directory)?;
    let file = tempfile::NamedTempFile::new_in(scratch.path())?;
    let mut copy = Connection::open(file.path())?;
    // The destination is private. Lock contention here is a fault, and the
    // pinned source snapshot removes the restart-on-writes behavior of Backup.
    copy.busy_timeout(std::time::Duration::ZERO)?;
    {
        let backup = Backup::new(source, &mut copy)?;
        loop {
            check()?;
            match backup.step(128)? {
                StepResult::Done => break,
                StepResult::More => {}
                _ => return Err(Error::LockTimeout),
            }
        }
    }
    check()?;
    let mode: String = copy.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))?;
    if mode != "delete" {
        return Err(Error::Invalid(format!(
            "backup retained journal mode {mode}"
        )));
    }
    let integrity: String = copy.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(Error::UnsupportedSchema(format!(
            "backup integrity check: {integrity}"
        )));
    }
    copy.close().map_err(|(_, error)| error)?;
    Ok(StagedBackup {
        file,
        destination,
        directory,
        _scratch: scratch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn cancellation_and_no_clobber_remove_staging() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("copy.db");
        let source = Connection::open_in_memory().unwrap();
        source
            .execute_batch("CREATE TABLE data AS SELECT zeroblob(2097152) AS bytes")
            .unwrap();
        let chunks = Cell::new(0);
        let result = stage(&source, None, &destination, &|| {
            chunks.set(chunks.get() + 1);
            if chunks.get() > 2 {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        });
        assert!(matches!(result, Err(Error::Cancelled)));
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);

        let stage_copy = || stage(&source, None, &destination, &|| Ok(())).unwrap();
        let staged = stage_copy();
        assert!(matches!(
            staged.publish(|| Err(Error::Cancelled)),
            Err(Error::Cancelled)
        ));
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);

        let staged = stage_copy();
        let other = Connection::open_in_memory().unwrap();
        other
            .execute_batch("CREATE TABLE data AS SELECT zeroblob(16) AS bytes")
            .unwrap();
        #[cfg(windows)]
        let competing_path = dir.path().join("COPY.DB");
        #[cfg(not(windows))]
        let competing_path = destination.clone();
        let competing = stage(&other, None, &competing_path, &|| Ok(())).unwrap();
        staged.publish(|| Ok(())).unwrap();
        let bytes = std::fs::read(&destination).unwrap();
        assert!(matches!(
            competing.publish(|| Ok(())),
            Err(Error::DestinationExists(_))
        ));
        assert_eq!(std::fs::read(&destination).unwrap(), bytes);
        let winner = Connection::open(destination).unwrap();
        let integrity: String = winner
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        assert_eq!(
            winner
                .query_row("SELECT length(bytes) FROM data", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            2097152
        );
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }
}
