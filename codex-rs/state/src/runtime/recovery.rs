//! Backup-and-rebuild support for Codex runtime SQLite databases.
//!
//! Codex keeps several independent runtime SQLite databases under one SQLite
//! home. When SQLite reports that one of them is corrupt, automatic recovery
//! moves only that database file and its sidecars into a backup folder so the
//! other databases keep their data.

mod initialization_lock;
mod sqlite_errors;

use std::path::Path;
use std::path::PathBuf;
pub use sqlite_errors::is_sqlite_corruption_error;
pub use sqlite_errors::runtime_db_path_for_corruption_error;
pub use sqlite_errors::sqlite_error_detail_is_corruption;
pub use sqlite_errors::sqlite_error_detail_is_lock;
pub(crate) use sqlite_errors::RuntimeDbInitError;
pub(super) use initialization_lock::lock_runtime_initialization;
use initialization_lock::lock_initializer_file;
use initialization_lock::lock_initializers;

const BACKUP_DIR_NAME: &str = "db-backups";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeDbBackup {
    /// Path where the runtime database or sidecar lived before it was moved.
    pub original_path: PathBuf,
    /// Path where the runtime database or sidecar was backed up.
    pub backup_path: PathBuf,
}

#[derive(Debug)]
struct PartialBackupError {
    source: std::io::Error,
    backups: Vec<RuntimeDbBackup>,
}

impl std::fmt::Display for PartialBackupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "backup failed: {}", self.source)?;
        for backup in &self.backups {
            write!(
                f,
                "; moved {} to {}",
                backup.original_path.display(),
                backup.backup_path.display()
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for PartialBackupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn partial_backup_error(source: std::io::Error, backups: Vec<RuntimeDbBackup>) -> std::io::Error {
    std::io::Error::new(source.kind(), PartialBackupError { source, backups })
}

/// An obstructing file can't contain the normal lock directory. Use a lock in
/// its backup directory (which recovery already needs to create) and recheck
/// the obstruction under that lock. No database can be open at the file.
/// `Some` means this path observed an obstruction, even if another owner
/// moved it first. Recovery must recheck the database under the new lock.
pub(super) async fn repair_obstructed_sqlite_home(
    home: &Path,
) -> std::io::Result<Option<Vec<RuntimeDbBackup>>> {
    match tokio::fs::metadata(home).await {
        Ok(metadata) if !metadata.is_dir() => {}
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    }
    let legacy_owners = lock_initializers(home, None, false).await?;
    let home = home.to_path_buf();
    let backup_root = obstructed_home_backup_parent(&home)?;
    tokio::fs::create_dir_all(&backup_root).await?;
    let obstruction_owner =
        lock_initializer_file(backup_root.join(".initialize-home.lock")).await?;
    tokio::spawn(async move {
        let _owners = (legacy_owners, obstruction_owner);
        match tokio::fs::metadata(&home).await {
            Ok(metadata) if !metadata.is_dir() => backup_blocking_sqlite_home(&home).await.map(Some),
            Ok(_) => Ok(Some(Vec::new())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Some(Vec::new())),
            Err(err) => Err(err),
        }
    })
    .await
    .map_err(std::io::Error::other)?
}

pub(super) async fn backup_runtime_db_files(db_path: &Path) -> std::io::Result<Vec<RuntimeDbBackup>> {
    let sqlite_home = db_path.parent().ok_or_else(|| {
        std::io::Error::other(format!(
            "database path does not have a parent directory: {}",
            db_path.display()
        ))
    })?;
    // A crash between moves must not let a fresh main database open
    // against the previous WAL. Initialization and backup share the lock.
    let marker = backup_marker(db_path);
    let witness = tokio::fs::OpenOptions::new().write(true).create_new(true)
        .open(&marker).await?;
    let synced = witness.sync_all().await;
    drop(witness);
    if let Err(error) = synced {
        tokio::fs::remove_file(&marker).await?;
        return Err(error);
    }
    let result = backup_sqlite_paths(sqlite_home, sqlite_paths(db_path)).await;
    match result {
        Ok(backups) => match tokio::fs::remove_file(&marker).await {
            Ok(()) => Ok(backups),
            Err(error) => Err(partial_backup_error(error, backups)),
        },
        Err(error) => {
            // A failed preflight with no moved files needs no manual repair.
            if !error.get_ref().and_then(|inner| inner.downcast_ref::<PartialBackupError>())
                .is_some_and(|partial| !partial.backups.is_empty())
            {
                tokio::fs::remove_file(&marker).await?;
            }
            Err(error)
        }
    }
}

fn backup_marker(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".backup-pending");
    PathBuf::from(name)
}

pub(super) async fn require_complete_backup(path: &Path) -> std::io::Result<()> {
    let marker = backup_marker(path);
    if tokio::fs::try_exists(&marker).await? {
        return Err(std::io::Error::other(format!(
            "incomplete database backup: {}; reconcile the database and sidecars with {BACKUP_DIR_NAME} before clearing the marker",
            marker.display()
        )));
    }
    Ok(())
}

async fn backup_sqlite_paths(
    sqlite_home: &Path,
    paths: impl IntoIterator<Item = PathBuf>,
) -> std::io::Result<Vec<RuntimeDbBackup>> {
    let backup_dir = create_unique_backup_dir(sqlite_home.join(BACKUP_DIR_NAME).as_path()).await?;
    let mut backups = Vec::new();

    for path in paths {
        let result = async {
            if !tokio::fs::try_exists(path.as_path()).await? {
                return Ok(None);
            }
            let backup_path = backup_dir.join(file_name(path.as_path())?);
            if tokio::fs::try_exists(&backup_path).await? {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "backup destination already exists: {}",
                        backup_path.display()
                    ),
                ));
            }
            tokio::fs::rename(path.as_path(), backup_path.as_path()).await?;
            Ok(Some(RuntimeDbBackup {
                original_path: path,
                backup_path,
            }))
        }
        .await;
        match result {
            Ok(Some(backup)) => backups.push(backup),
            Ok(None) => {}
            // Retain partial effects even under recovery ownership; filesystem
            // errors do not establish that reversing the moves is safe. Report
            // every completed move so the original bytes remain recoverable.
            Err(source) => return Err(partial_backup_error(source, backups)),
        }
    }

    if backups.is_empty() {
        let _ = tokio::fs::remove_dir(backup_dir).await;
        return Err(std::io::Error::other(
            "no Codex runtime database files were found to back up",
        ));
    }

    Ok(backups)
}

fn obstructed_home_backup_parent(sqlite_home: &Path) -> std::io::Result<PathBuf> {
    let parent = sqlite_home.parent().ok_or_else(|| {
        std::io::Error::other(format!(
            "cannot create a backup folder for {}",
            sqlite_home.display()
        ))
    })?;
    let mut backup_dir_name = file_name(sqlite_home)?.to_os_string();
    backup_dir_name.push(format!(".{BACKUP_DIR_NAME}"));
    Ok(parent.join(backup_dir_name))
}

async fn backup_blocking_sqlite_home(sqlite_home: &Path) -> std::io::Result<Vec<RuntimeDbBackup>> {
    let backup_parent = obstructed_home_backup_parent(sqlite_home)?;
    let backup_dir = create_unique_backup_dir(backup_parent.as_path()).await?;
    let backup_path = backup_dir.join(file_name(sqlite_home)?);
    tokio::fs::rename(sqlite_home, backup_path.as_path()).await?;
    let backups = vec![RuntimeDbBackup {
        original_path: sqlite_home.to_path_buf(),
        backup_path,
    }];
    if let Err(source) = tokio::fs::create_dir_all(sqlite_home).await {
        return Err(partial_backup_error(source, backups));
    }
    Ok(backups)
}

fn sqlite_paths(db_path: &Path) -> Vec<PathBuf> {
    // Existing rollback-journal databases retain DELETE mode on reopen. Preserve
    // their journal with the database rather than leaving a stale sidecar behind.
    let mut journal_path = db_path.as_os_str().to_os_string();
    journal_path.push("-journal");
    let mut wal_path = db_path.as_os_str().to_os_string();
    wal_path.push("-wal");
    let mut shm_path = db_path.as_os_str().to_os_string();
    shm_path.push("-shm");
    vec![
        db_path.to_path_buf(),
        PathBuf::from(journal_path),
        PathBuf::from(wal_path),
        PathBuf::from(shm_path),
    ]
}

async fn create_unique_backup_dir(backup_parent: &Path) -> std::io::Result<PathBuf> {
    tokio::fs::create_dir_all(backup_parent).await?;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let mut sequence = 0_u32;
    loop {
        let backup_dir = backup_parent.join(format!("sqlite-{timestamp}-{sequence}"));
        match tokio::fs::create_dir(backup_dir.as_path()).await {
            Ok(()) => return Ok(backup_dir),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                sequence += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

fn file_name(path: &Path) -> std::io::Result<&std::ffi::OsStr> {
    path.file_name().ok_or_else(|| {
        std::io::Error::other(format!(
            "cannot create a backup name for {}",
            path.display()
        ))
    })
}
