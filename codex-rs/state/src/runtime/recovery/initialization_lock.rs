//! Owns the cross-process lock held while a runtime database is initialized.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use super::file_name;

const INITIALIZATION_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// Initializers and quarantine operations use per-database locks in the SQLite
/// home. Hold the former cache-scoped lock as well when available, so existing
/// launchers with the same cache keep coordinating during upgrades.
pub(in crate::runtime) async fn lock_runtime_initialization(
    home: &Path,
    database: Option<&Path>,
) -> std::io::Result<Vec<std::fs::File>> {
    // No database can be opened until the home is a directory. In particular,
    // normal startup never moves a file obstructing the home.
    tokio::fs::create_dir_all(home).await?;
    lock_initializers(home, database, true).await
}

pub(super) async fn lock_initializers(
    home: &Path,
    database: Option<&Path>,
    shared_home: bool,
) -> std::io::Result<Vec<std::fs::File>> {
    let database = database.map(file_name).transpose()?.map(ToOwned::to_owned);
    let home = home.to_path_buf();
    let paths = tokio::task::spawn_blocking(move || {
        let home = initialization_home_identity(&home)?;
        let mut names = super::super::runtime_db_paths(&home)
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

pub(super) async fn lock_initializer_file(path: PathBuf) -> std::io::Result<std::fs::File> {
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
