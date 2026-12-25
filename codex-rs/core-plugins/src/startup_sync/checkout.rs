//! Owns the published curated checkout, with the locks that protect reading or replacing it.

use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use tempfile::TempDir;
use tracing::warn;

use super::Deadline;
use super::Refresh;
use super::SyncError;

const CURATED_PLUGINS_RELATIVE_DIR: &str = ".tmp/plugins";

const CURATED_PLUGINS_SHA_FILE: &str = ".tmp/plugins.sha";

const CURATED_PLUGINS_SYNC_LOCK_FILE: &str = ".tmp/plugins.sync.lock";

pub(super) const CURATED_PLUGINS_PUBLICATION_LOCK_FILE: &str = ".tmp/plugins.publication.lock";

pub(super) const CURATED_PLUGINS_LOCK_POLL_INTERVAL: Duration = Duration::from_millis(100);

const CURATED_MARKETPLACE_MANIFEST: &str = ".agents/plugins/marketplace.json";

const CURATED_API_MARKETPLACE_MANIFEST: &str = ".agents/plugins/api_marketplace.json";

pub fn curated_plugins_repo_path(codex_home: &Path) -> PathBuf {
    codex_home.join(CURATED_PLUGINS_RELATIVE_DIR)
}

pub(crate) fn curated_plugins_marketplace_path(codex_home: &Path) -> PathBuf {
    curated_plugins_repo_path(codex_home).join(CURATED_MARKETPLACE_MANIFEST)
}

pub fn curated_plugins_api_marketplace_path(codex_home: &Path) -> PathBuf {
    curated_plugins_repo_path(codex_home).join(CURATED_API_MARKETPLACE_MANIFEST)
}

pub(super) const CURATED_TREE_REVISION: &str = ".codex-curated-revision";

const CURATED_PREVIOUS_TREE: &str = ".tmp/plugins.previous";

/// `read_curated_plugins_sha` found no checkout to install or refresh from.
pub(crate) const CURATED_SHA_UNAVAILABLE: &str = "local curated marketplace sha is not available";

pub fn read_curated_plugins_sha(codex_home: &Path) -> Option<String> {
    read_tree_revision(codex_home).ok().flatten()
}

pub(super) fn curated_plugins_sha_path(codex_home: &Path) -> PathBuf {
    codex_home.join(CURATED_PLUGINS_SHA_FILE)
}

/// Exclusive snapshot authority shared by curated installs, cache refreshes, and publishers.
/// Acquire before cache-entry/config locks; never reacquire recursively.
pub(crate) fn lock_curated_plugins_startup_sync(codex_home: &Path) -> Result<File, String> {
    let file = open_curated_lock(codex_home, CURATED_PLUGINS_SYNC_LOCK_FILE, "sync")?;
    file.lock()
        .map_err(|err| format!("failed to lock curated plugins sync: {err}"))?;
    if curated_checkout_needs_restore(codex_home)? {
        let publication = open_curated_lock(codex_home, CURATED_PLUGINS_PUBLICATION_LOCK_FILE, "publication")?;
        publication.lock().map_err(publication_not_locked)?;
        restore_curated_checkout(codex_home)?;
    }
    Ok(file)
}

/// Short-lived catalog read lease; independent of the refresh gate and snapshot lock.
/// Acquire only on a blocking thread. Readers never acquire the snapshot lock
/// while holding this lease; publishers always take the snapshot lock first.
pub(crate) fn lock_curated_plugins_catalog(codex_home: &Path) -> Result<File, String> {
    let file = open_curated_lock(codex_home, CURATED_PLUGINS_PUBLICATION_LOCK_FILE, "publication")?;
    file.lock_shared()
        .map_err(publication_not_locked)?;
    if !curated_checkout_needs_restore(codex_home)? {
        return Ok(file);
    }
    drop(file);
    let _snapshot = lock_curated_plugins_startup_sync(codex_home)?;
    let file = open_curated_lock(codex_home, CURATED_PLUGINS_PUBLICATION_LOCK_FILE, "publication")?;
    file.lock_shared()
        .map_err(publication_not_locked)?;
    Ok(file)
}

fn publication_not_locked(err: io::Error) -> String {
    format!("failed to lock curated plugins publication: {err}")
}

/// The checkout path is a root, so nothing can be staged beside it.
pub(super) fn curated_repo_without_parent(repo_path: &Path) -> String {
    format!(
        "failed to determine curated plugins parent directory for {}",
        repo_path.display()
    )
}

pub(super) fn open_curated_lock(codex_home: &Path, relative: &str, context: &str) -> Result<File, String> {
    std::fs::create_dir_all(codex_home.join(".tmp"))
        .map_err(|err| format!("failed to create curated plugins {context} directory: {err}"))?;
    File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(codex_home.join(relative))
        .map_err(|err| format!("failed to open curated plugins {context} lock: {err}"))
}

pub(super) fn try_lock(file: &File, write: bool, context: &str) -> Result<bool, SyncError> {
    let result = if write { file.try_lock() } else { file.try_lock_shared() };
    match result {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(err)) => Err(SyncError::Local(format!(
            "failed to lock curated plugins {context}: {err}"
        ))),
    }
}

fn wait_for_lock(
    file: File,
    write: bool,
    context: &str,
    deadline: Deadline,
) -> Result<File, SyncError> {
    loop {
        let remaining = deadline.remaining(context)?;
        if try_lock(&file, write, context)? {
            deadline.remaining(context)?;
            return Ok(file);
        }
        std::thread::sleep(remaining.min(CURATED_PLUGINS_LOCK_POLL_INTERVAL));
    }
}

pub(super) fn lock_publication_until(codex_home: &Path, write: bool, deadline: Deadline) -> Result<File, SyncError> {
    let file = open_curated_lock(codex_home, CURATED_PLUGINS_PUBLICATION_LOCK_FILE, "publication")
        .map_err(SyncError::Local)?;
    wait_for_lock(file, write, "publication", deadline)
}

pub(super) fn lock_snapshot_until(codex_home: &Path, deadline: Deadline) -> Result<File, SyncError> {
    let file = open_curated_lock(codex_home, CURATED_PLUGINS_SYNC_LOCK_FILE, "sync")
        .map_err(SyncError::Local)?;
    wait_for_lock(file, true, "sync", deadline)
}

pub(super) fn marketplace_manifest_present(repo_path: &Path) -> Result<bool, SyncError> {
    let manifest_path = repo_path.join(CURATED_MARKETPLACE_MANIFEST);
    match std::fs::metadata(&manifest_path) {
        Ok(metadata) => Ok(metadata.is_file()
            && crate::marketplace::validate_marketplace_root(repo_path)
                .is_ok_and(|name| name == crate::OPENAI_CURATED_MARKETPLACE_NAME)),
        Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            Ok(false)
        }
        Err(err) => Err(SyncError::Local(format!(
            "failed to inspect curated plugins marketplace manifest at {}: {err}",
            manifest_path.display()
        ))),
    }
}

// Read only under a publication lease: the manifest and revision must describe the same tree.
pub(super) fn committed_revision(codex_home: &Path) -> Result<Option<String>, SyncError> {
    if !marketplace_manifest_present(&curated_plugins_repo_path(codex_home))? {
        return Ok(None);
    }
    read_tree_revision(codex_home)
}

fn read_tree_revision(codex_home: &Path) -> Result<Option<String>, SyncError> {
    let embedded = curated_plugins_repo_path(codex_home).join(CURATED_TREE_REVISION);
    let sha_path = match std::fs::symlink_metadata(&embedded) {
        Ok(_) => embedded,
        Err(error) if error.kind() == io::ErrorKind::NotFound => curated_plugins_sha_path(codex_home),
        Err(error) => return Err(SyncError::Local(format!("failed to inspect curated revision: {error}"))),
    };
    match std::fs::read_to_string(&sha_path) {
        Ok(sha) => {
            let sha = sha.trim();
            Ok((!sha.is_empty()).then(|| sha.to_string()))
        }
        Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidData) => {
            Ok(None)
        }
        Err(err) => Err(SyncError::Local(format!(
            "failed to read curated plugins revision at {}: {err}",
            sha_path.display()
        ))),
    }
}

pub(super) fn ensure_marketplace_manifest_exists(repo_path: &Path) -> Result<(), SyncError> {
    if marketplace_manifest_present(repo_path)? {
        return Ok(());
    }
    Err(SyncError::Archive(format!(
        "curated plugins archive missing or has an invalid marketplace manifest at {}",
        repo_path.join(CURATED_MARKETPLACE_MANIFEST).display()
    )))
}

pub(super) fn activate_curated_repo(
    refresh: &Refresh<'_>,
    staged_repo_dir: TempDir,
    revision: &str,
) -> Result<String, SyncError> {
    let repo_path = curated_plugins_repo_path(refresh.home);
    let sha_path = curated_plugins_sha_path(refresh.home);
    refresh.deadline.remaining("preparing curated plugins publication")?;
    // The revision moves with the tree. A crash between checkout activation
    // and the compatibility sidecar update cannot associate it with an old SHA.
    let tree_sha = staged_repo_dir.path().join(CURATED_TREE_REVISION);
    let embedded = stage_curated_plugins_sha(&tree_sha, revision).map_err(SyncError::Local)?;
    publish_curated_plugins_sha(embedded, &tree_sha).map_err(SyncError::Local)?;
    let staged_sha = stage_curated_plugins_sha(&sha_path, revision).map_err(SyncError::Local)?;
    let parent = repo_path.parent().ok_or_else(|| {
        SyncError::Local(curated_repo_without_parent(&repo_path))
    })?;
    let previous = refresh.home.join(CURATED_PREVIOUS_TREE);
    let retired = tempfile::Builder::new().prefix("plugins-backup-").tempdir_in(parent)
        .map_err(|err| SyncError::Local(format!("failed to stage retired curated checkout: {err}")))?;
    {
        let _snapshot = lock_snapshot_until(refresh.home, refresh.deadline)?;
        let _publication = lock_publication_until(refresh.home, true, refresh.deadline)?;
        restore_curated_checkout(refresh.home).map_err(SyncError::Local)?;
        if let Some(sha) = refresh.superseding_revision()? {
            return Ok(sha);
        }
        refresh.deadline.remaining("publishing curated plugins")?;
        let local = |err: io::Error| SyncError::Local(format!("curated checkout publication failed: {err}"));
        if previous.try_exists().map_err(local)? {
            std::fs::rename(&previous, retired.path().join("earlier")).map_err(local)?;
        }
        let had_previous = repo_path.try_exists().map_err(local)?;
        if had_previous {
            std::fs::rename(&repo_path, &previous).map_err(local)?;
        }
        if let Err(error) = std::fs::rename(staged_repo_dir.path(), &repo_path) {
            restore_curated_checkout(refresh.home).map_err(SyncError::Local)?;
            return Err(local(error));
        }
        if let Err(error) = publish_curated_plugins_sha(staged_sha, &sha_path) {
            std::fs::rename(&repo_path, staged_repo_dir.path()).map_err(|rollback| {
                SyncError::Local(format!("{error}; failed to retire replacement: {rollback}"))
            })?;
            restore_curated_checkout(refresh.home).map_err(SyncError::Local)?;
            return Err(SyncError::Local(error));
        }
        if had_previous && let Err(err) = std::fs::rename(&previous, retired.path().join("repo")) {
            warn!(target: super::LOG_TARGET, "could not retire previous curated checkout; retained for next refresh: {err}");
        }
    }
    // Release both snapshot locks before recursively deleting retired trees.
    drop(retired);
    Ok(revision.to_string())
}

fn curated_checkout_needs_restore(codex_home: &Path) -> Result<bool, String> {
    let inspect = |path: &Path| path.try_exists().map_err(|err| format!(
        "failed to inspect curated checkout state at {}: {err}", path.display()
    ));
    Ok(!inspect(&curated_plugins_repo_path(codex_home))?
        && inspect(&codex_home.join(CURATED_PREVIOUS_TREE))?)
}

// Restore a tree retired before activation. If the new tree is already live,
// its embedded revision is authoritative even if the sidecar write was interrupted.
pub(super) fn recover_and_read_committed_revision(
    codex_home: &Path,
    deadline: Deadline,
) -> Result<Option<String>, SyncError> {
    let publication = lock_publication_until(codex_home, false, deadline)?;
    if !curated_checkout_needs_restore(codex_home).map_err(SyncError::Local)? {
        return committed_revision(codex_home);
    }
    drop(publication);
    let _snapshot = lock_snapshot_until(codex_home, deadline)?;
    let _publication = lock_publication_until(codex_home, true, deadline)?;
    restore_curated_checkout(codex_home).map_err(SyncError::Local)?;
    committed_revision(codex_home)
}

fn restore_curated_checkout(codex_home: &Path) -> Result<(), String> {
    if curated_checkout_needs_restore(codex_home)? {
        std::fs::rename(codex_home.join(CURATED_PREVIOUS_TREE), curated_plugins_repo_path(codex_home))
            .map_err(|err| format!("failed to restore interrupted curated checkout: {err}"))?;
    }
    Ok(())
}

pub(super) fn stage_curated_plugins_sha(
    sha_path: &Path,
    revision: &str,
) -> Result<tempfile::NamedTempFile, String> {
    use std::io::Write;

    let stage_revision = || -> std::io::Result<_> {
        let parent = sha_path.parent().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "SHA path has no parent")
        })?;
        std::fs::create_dir_all(parent)?;
        let mut staged_sha = tempfile::NamedTempFile::new_in(parent)?;
        writeln!(staged_sha, "{revision}")?;
        staged_sha.as_file().sync_all()?;
        Ok(staged_sha)
    };
    stage_revision().map_err(|err| curated_plugins_sha_write_error(sha_path, err))
}

pub(super) fn publish_curated_plugins_sha(
    staged_sha: tempfile::NamedTempFile,
    sha_path: &Path,
) -> Result<(), String> {
    // Commit last: an error tells the caller to restore the previous checkout.
    staged_sha
        .persist(sha_path)
        .map(|_| ())
        .map_err(|err| curated_plugins_sha_write_error(sha_path, err.error))
}

fn curated_plugins_sha_write_error(sha_path: &Path, err: std::io::Error) -> String {
    format!(
        "failed to write curated plugins sha file {}: {err}",
        sha_path.display()
    )
}
