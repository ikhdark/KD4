//! Backup-and-rebuild support for Codex runtime SQLite databases.
//!
//! Codex keeps several independent runtime SQLite databases under one SQLite
//! home. When SQLite reports that one of them is corrupt, automatic recovery
//! moves only that database file and its sidecars into a backup folder so the
//! other databases keep their data.

mod initialization_lock;
mod quarantine;
mod sqlite_errors;

use std::path::Path;
use std::path::PathBuf;
pub use sqlite_errors::is_sqlite_corruption_error;
pub use sqlite_errors::runtime_db_path_for_corruption_error;
pub use sqlite_errors::sqlite_error_detail_is_corruption;
pub use sqlite_errors::sqlite_error_detail_is_lock;
pub(crate) use sqlite_errors::RuntimeDbInitError;
pub(super) use sqlite_errors::SQLITE_CANTOPEN;
pub(super) use sqlite_errors::SQLITE_ERROR;
pub(super) use sqlite_errors::SQLITE_IOERR;
pub(super) use sqlite_errors::SQLITE_READONLY;
pub(super) use sqlite_errors::sqlite_content_error;
pub(super) use sqlite_errors::sqlite_primary_code;
pub(super) use initialization_lock::lock_runtime_initialization;
use initialization_lock::lock_initializer_file;
pub(super) use quarantine::Initialization;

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
    let home = home.to_path_buf();
    let backup_root = obstructed_home_backup_parent(&home)?;
    tokio::fs::create_dir_all(&backup_root).await?;
    let obstruction_owner =
        lock_initializer_file(backup_root.join(".initialize-home.lock")).await?;
    tokio::spawn(async move {
        let _owner = obstruction_owner;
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
    let backup_dir = tokio::task::spawn_blocking(move || {
        BackupDirectory::create(&backup_parent).map(|name| name.path(&backup_parent))
    })
    .await
    .map_err(std::io::Error::other)??;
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

fn sqlite_paths(db_path: &Path) -> [PathBuf; 4] {
    // Existing rollback-journal databases retain DELETE mode on reopen. Preserve
    // their journal with the database rather than leaving a stale sidecar behind.
    let mut journal_path = db_path.as_os_str().to_os_string();
    journal_path.push("-journal");
    let mut wal_path = db_path.as_os_str().to_os_string();
    wal_path.push("-wal");
    let mut shm_path = db_path.as_os_str().to_os_string();
    shm_path.push("-shm");
    [
        db_path.to_path_buf(),
        PathBuf::from(journal_path),
        PathBuf::from(wal_path),
        PathBuf::from(shm_path),
    ]
}

// Journal only the generated components, never an arbitrary destination path.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BackupDirectory {
    timestamp: u64,
    sequence: u32,
}

impl BackupDirectory {
    fn path(&self, parent: &Path) -> PathBuf {
        parent.join(format!("sqlite-{}-{}", self.timestamp, self.sequence))
    }

    fn create(parent: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(parent)?;
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs());
        let mut directory = Self { timestamp, sequence: 0 };
        loop {
            match std::fs::create_dir(directory.path(parent)) {
                Ok(()) => return Ok(directory),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    directory.sequence = directory.sequence.checked_add(1).ok_or(err)?;
                }
                Err(err) => return Err(err),
            }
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
