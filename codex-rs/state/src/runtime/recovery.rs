//! Backup-and-rebuild support for Codex runtime SQLite databases.
//!
//! Codex keeps several independent runtime SQLite databases under one SQLite
//! home. When SQLite reports that one of them is corrupt, automatic recovery
//! moves only that database file and its sidecars into a backup folder so the
//! other databases keep their data.

use std::borrow::Cow;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

const BACKUP_DIR_NAME: &str = "db-backups";
const INITIALIZATION_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// Initializers and quarantine operations use per-database locks in the SQLite
/// home. Hold the former cache-scoped lock as well when available, so existing
/// launchers with the same cache keep coordinating during upgrades.
pub(super) async fn lock_runtime_initialization(
    home: &Path,
    database: Option<&Path>,
) -> std::io::Result<Vec<std::fs::File>> {
    // No database can be opened until the home is a directory. In particular,
    // normal startup never moves a file obstructing the home.
    tokio::fs::create_dir_all(home).await?;
    lock_initializers(home, database, true).await
}

async fn lock_initializers(
    home: &Path,
    database: Option<&Path>,
    shared_home: bool,
) -> std::io::Result<Vec<std::fs::File>> {
    let database = database.map(file_name).transpose()?.map(ToOwned::to_owned);
    let home = home.to_path_buf();
    let paths = tokio::task::spawn_blocking(move || {
        let home = initialization_home_identity(&home)?;
        let mut names = super::runtime_db_paths(&home)
            .into_iter()
            .map(|db| file_name(&db.path).map(ToOwned::to_owned))
            .collect::<std::io::Result<Vec<_>>>()?;
        if let Some(database) = database
            && names.contains(&database)
        {
            names.retain(|name| *name == database);
        }
        names.sort();
        for name in &mut names {
            name.push(".initialize.lock");
        }
        let mut paths = Vec::new();
        if let Some(legacy) = initialization_lock_directory(&home) {
            std::fs::create_dir_all(&legacy)?;
            paths.extend(names.iter().map(|name| legacy.join(name)));
        }
        if shared_home {
            let shared = home.join(".sqlite-initialization-v1");
            std::fs::create_dir_all(&shared)?;
            paths.extend(names.iter().map(|name| shared.join(name)));
        }
        Ok::<_, std::io::Error>(paths)
    })
    .await
    .map_err(std::io::Error::other)??;

    let mut owners = Vec::with_capacity(paths.len());
    for path in paths {
        owners.push(lock_initializer_file(path).await?);
    }
    Ok(owners)
}

async fn lock_initializer_file(path: PathBuf) -> std::io::Result<std::fs::File> {
    let file = tokio::task::spawn_blocking(move || {
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
    })
    .await
    .map_err(std::io::Error::other)??;
    // Keep lock contention in the cancellable future, rather than blocking a
    // Tokio shutdown on a native blocking lock.
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                tokio::time::sleep(INITIALIZATION_LOCK_RETRY_INTERVAL).await;
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
    }
}

fn initialization_home_identity(home: &Path) -> std::io::Result<PathBuf> {
    let mut ancestor = std::path::absolute(home)?;
    let mut missing = Vec::new();
    loop {
        match std::fs::canonicalize(&ancestor) {
            Ok(mut canonical) => {
                for component in missing.into_iter().rev() { canonical.push(component); }
                return Ok(canonical);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                missing.push(ancestor.file_name().ok_or_else(|| std::io::Error::other("SQLite home has no stable identity"))?.to_os_string());
                ancestor = ancestor.parent().ok_or_else(|| std::io::Error::other("SQLite home has no existing ancestor"))?.to_path_buf();
            }
            Err(err) => return Err(err),
        }
    }
}

fn initialization_lock_directory(home: &Path) -> Option<PathBuf> {
    use sha2::Digest;
    let key = sha2::Sha256::digest(home.as_os_str().as_encoded_bytes()).iter()
        .map(|byte| format!("{byte:02x}")).collect::<String>();
    dirs::cache_dir().map(|cache| cache.join("codex").join("sqlite-initialization-v1").join(key))
}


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

#[derive(Debug)]
pub(crate) struct RuntimeDbInitError {
    label: &'static str,
    operation: &'static str,
    path: PathBuf,
    source: anyhow::Error,
}

impl RuntimeDbInitError {
    pub(crate) fn new(
        label: &'static str,
        operation: &'static str,
        path: &Path,
        source: anyhow::Error,
    ) -> Self {
        Self {
            label,
            operation,
            path: path.to_path_buf(),
            source,
        }
    }

    fn path(&self) -> &Path {
        self.path.as_path()
    }
}

impl std::fmt::Display for RuntimeDbInitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "failed to {} {} at {}: {}",
            self.operation,
            self.label,
            self.path.display(),
            self.source
        )
    }
}

impl std::error::Error for RuntimeDbInitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Move one Codex runtime SQLite database out of the way so that database can
/// be recreated without discarding unrelated runtime databases.
pub async fn backup_runtime_db_for_fresh_start(
    db_path: &Path,
) -> std::io::Result<Vec<RuntimeDbBackup>> {
    let path = db_path.to_path_buf();
    let home = path
        .parent()
        .ok_or_else(|| std::io::Error::other("database has no parent"))?;
    if let Some(backups) = repair_obstructed_sqlite_home(home).await? {
        return Ok(backups);
    }
    let owners = lock_runtime_initialization(home, Some(&path)).await?;
    tokio::spawn(async move {
        // Once backup starts, keep ownership through the last filesystem move.
        let _owners = owners;
        backup_runtime_db_files(&path).await
    })
    .await
    .map_err(std::io::Error::other)?
}

/// An obstructing file can't contain the normal lock directory. Use a lock in
/// its backup directory (which recovery already needs to create) and recheck
/// the obstruction under that lock. No database can be open at the file.
/// `Some` means this path observed an obstruction, even if another owner
/// moved it first. A force-backup caller must not then move the fresh database.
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

pub fn runtime_db_path_for_corruption_error(err: &anyhow::Error) -> Option<PathBuf> {
    if !is_sqlite_corruption_error(err) {
        return None;
    }
    err.chain()
        .find_map(|source| source.downcast_ref::<RuntimeDbInitError>())
        .map(|err| err.path().to_path_buf())
}

pub fn is_sqlite_corruption_error(err: &anyhow::Error) -> bool {
    err.chain().any(sqlite_error_source_is_corruption)
}

fn sqlite_error_source_is_corruption(source: &(dyn std::error::Error + 'static)) -> bool {
    let Some(err) = source.downcast_ref::<sqlx::Error>() else {
        return false;
    };
    let sqlx::Error::Database(database_error) = err else {
        return false;
    };
    sqlite_error_detail_is_corruption(database_error.message())
        || database_error
            .code()
            .is_some_and(sqlite_database_code_is_corruption)
}

fn sqlite_database_code_is_corruption(code: Cow<'_, str>) -> bool {
    matches!(
        code.as_ref().to_ascii_lowercase().as_str(),
        "11" | "26" | "sqlite_corrupt" | "sqlite_notadb"
    )
}

pub fn sqlite_error_detail_is_corruption(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    detail.contains("database disk image is malformed")
        || detail.contains("database schema is malformed")
        || detail.contains("database is corrupt")
        || detail.contains("file is not a database")
        || detail.contains("sqlite_corrupt")
        || detail.contains("sqlite_notadb")
        || detail.contains("(code: 11)")
        || detail.contains("(code: 26)")
}

pub fn sqlite_error_detail_is_lock(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    detail.contains("database is locked") || detail.contains("database is busy")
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

