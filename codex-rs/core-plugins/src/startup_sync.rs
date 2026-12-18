use std::cell::Cell;
use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_http_client::RouteAwareClientPool;
use codex_otel::CURATED_PLUGINS_STARTUP_SYNC_FINAL_METRIC;
use codex_otel::CURATED_PLUGINS_STARTUP_SYNC_METRIC;
use tempfile::TempDir;
use tracing::warn;

use codex_login::default_client::create_client_pool_without_request_logging;

mod archive;
mod git;

use archive::sync_openai_plugins_repo_via_backup_archive;
use archive::sync_openai_plugins_repo_via_http;
use git::sync_openai_plugins_repo_via_git;

const GITHUB_API_BASE_URL: &str = "https://api.github.com";
const CURATED_PLUGINS_BACKUP_ARCHIVE_API_URL: &str =
    "https://chatgpt.com/backend-api/plugins/export/curated";
const CURATED_PLUGINS_RELATIVE_DIR: &str = ".tmp/plugins";
const CURATED_PLUGINS_SHA_FILE: &str = ".tmp/plugins.sha";
const CURATED_PLUGINS_REFRESH_LOCK_FILE: &str = ".tmp/plugins.refresh.lock";
const CURATED_PLUGINS_SYNC_LOCK_FILE: &str = ".tmp/plugins.sync.lock";
const CURATED_PLUGINS_PUBLICATION_LOCK_FILE: &str = ".tmp/plugins.publication.lock";
const CURATED_PLUGINS_REFRESH_BUDGET: Duration = Duration::from_secs(60);
const CURATED_PLUGINS_BOOTSTRAP_BUDGET: Duration = Duration::from_secs(120);
const CURATED_PLUGINS_LOCK_POLL_INTERVAL: Duration = Duration::from_millis(100);
const CURATED_PLUGINS_STALE_SCAN_LIMIT: usize = 256;
const CURATED_PLUGINS_STALE_DELETE_LIMIT: usize = 2;
// Keep this comfortably above a normal sync attempt so we do not race another Codex process.
const CURATED_PLUGINS_STALE_TEMP_DIR_MAX_AGE: Duration = Duration::from_secs(10 * 60);
pub fn curated_plugins_repo_path(codex_home: &Path) -> PathBuf {
    codex_home.join(CURATED_PLUGINS_RELATIVE_DIR)
}

pub fn curated_plugins_api_marketplace_path(codex_home: &Path) -> PathBuf {
    curated_plugins_repo_path(codex_home).join(".agents/plugins/api_marketplace.json")
}

const CURATED_TREE_REVISION: &str = ".codex-curated-revision";
const CURATED_PREVIOUS_TREE: &str = ".tmp/plugins.previous";

pub fn read_curated_plugins_sha(codex_home: &Path) -> Option<String> {
    read_tree_revision(codex_home).ok().flatten()
}

fn curated_plugins_sha_path(codex_home: &Path) -> PathBuf {
    codex_home.join(CURATED_PLUGINS_SHA_FILE)
}

#[derive(Debug)]
enum SyncError {
    Transport(String),
    Archive(String),
    Local(String),
    Deadline(String),
}

impl SyncError {
    fn detail(&self) -> &str {
        match self {
            Self::Transport(detail)
            | Self::Archive(detail)
            | Self::Local(detail)
            | Self::Deadline(detail) => detail,
        }
    }

    fn deadline(context: &str) -> Self {
        Self::Deadline(format!("curated plugins sync budget exhausted during {context}"))
    }

    fn can_fallback(&self, deadline: Deadline) -> bool {
        matches!(self, Self::Transport(_) | Self::Archive(_)) && deadline.has_time()
    }
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.detail())
    }
}

#[derive(Clone, Copy)]
struct Deadline(Instant);

impl Deadline {
    fn has_time(self) -> bool {
        Instant::now() < self.0
    }

    // Bounds waits and prevents new work after expiry. Synchronous filesystem calls,
    // child teardown, and an in-progress publication or rollback must still finish.
    fn remaining(self, context: &str) -> Result<Duration, SyncError> {
        let remaining = self.0.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(SyncError::deadline(context));
        }
        Ok(remaining)
    }
}

struct Refresh<'a> {
    home: &'a Path,
    deadline: Deadline,
    starting_sha: Option<String>,
    swept_stale_dirs: Cell<bool>,
}

impl Refresh<'_> {
    fn prepare_staging(&self, repo_path: &Path) -> Result<TempDir, SyncError> {
        self.deadline.remaining("preparing curated plugins staging")?;
        // Run only when staging is needed, once for the whole fallback chain. Preserve
        // recovery from abandoned directories consuming local space without taking the
        // snapshot or publication lock.
        if !self.swept_stale_dirs.replace(true)
            && let Some(parent) = repo_path.parent()
        {
            remove_stale_curated_repo_temp_dirs(parent, self.deadline);
        }
        self.deadline.remaining("creating curated plugins staging")?;
        prepare_curated_repo_parent_and_temp_dir(repo_path).map_err(SyncError::Local)
    }

    // Call under a publication lease. An older process can publish without the new
    // refresh gate; don't overwrite its publication with a result staged concurrently.
    fn superseding_revision(&self) -> Result<Option<String>, SyncError> {
        Ok(committed_revision(self.home)?.filter(|sha| Some(sha) != self.starting_sha.as_ref()))
    }
}

pub fn sync_openai_plugins_repo(
    codex_home: &Path,
    http_client_factory: HttpClientFactory,
) -> Result<String, String> {
    sync_curated_plugins(codex_home, http_client_factory).map_err(|err| err.to_string())
}

fn sync_curated_plugins(
    codex_home: &Path,
    http_client_factory: HttpClientFactory,
) -> Result<String, SyncError> {
    let start = Instant::now();
    let refresh_deadline = Deadline(start + CURATED_PLUGINS_REFRESH_BUDGET);
    let bootstrap_deadline = Deadline(start + CURATED_PLUGINS_BOOTSTRAP_BUDGET);
    let gate = open_curated_lock(codex_home, CURATED_PLUGINS_REFRESH_LOCK_FILE, "refresh")
        .map_err(SyncError::Local)?;
    if !try_lock(&gate, true, "refresh")? {
        return consume_in_flight_refresh(codex_home, &gate, bootstrap_deadline);
    }

    let starting_sha = recover_and_read_committed_revision(codex_home, refresh_deadline)?;
    let refresh = Refresh {
        home: codex_home,
        deadline: if starting_sha.is_some() { refresh_deadline } else { bootstrap_deadline },
        starting_sha,
        swept_stale_dirs: Cell::new(false),
    };
    let http_clients =
        create_client_pool_without_request_logging(http_client_factory, ClientRouteClass::Api);
    refresh_curated_plugins(&refresh, &http_clients)
}

fn consume_in_flight_refresh(
    codex_home: &Path,
    gate: &File,
    deadline: Deadline,
) -> Result<String, SyncError> {
    let publication =
        open_curated_lock(codex_home, CURATED_PLUGINS_PUBLICATION_LOCK_FILE, "publication")
            .map_err(SyncError::Local)?;
    loop {
        let remaining = deadline.remaining("waiting for the in-flight curated plugins refresh")?;
        if try_lock(&publication, false, "publication")? {
            let sha = committed_revision(codex_home)?;
            publication.unlock().map_err(|err| {
                SyncError::Local(format!("failed to unlock curated plugins publication: {err}"))
            })?;
            if let Some(sha) = sha {
                return Ok(sha);
            }
        }

        if try_lock(gate, true, "refresh")? {
            // The owner may have published and released the gate since our last read.
            return recover_and_read_committed_revision(codex_home, deadline)?.ok_or_else(|| {
                SyncError::Local("in-flight curated plugins bootstrap did not publish a snapshot".to_string())
            });
        }
        std::thread::sleep(remaining.min(CURATED_PLUGINS_LOCK_POLL_INTERVAL));
    }
}

fn refresh_curated_plugins(
    refresh: &Refresh<'_>,
    http_clients: &RouteAwareClientPool,
) -> Result<String, SyncError> {
    let git_err = match sync_openai_plugins_repo_via_git(refresh, Path::new("git")) {
        Ok(revision) => {
            emit_curated_plugins_startup_sync_metric("git", "success");
            emit_curated_plugins_startup_sync_final_metric("git", "success");
            return Ok(revision);
        }
        Err(err) => err,
    };
    emit_curated_plugins_startup_sync_metric("git", "failure");
    if !git_err.can_fallback(refresh.deadline) {
        emit_curated_plugins_startup_sync_final_metric("git", "failure");
        return Err(git_err);
    }
    warn!(
        error = %git_err,
        "git sync failed for curated plugin sync; falling back to GitHub HTTP"
    );

    let http_err = match sync_openai_plugins_repo_via_http(refresh, GITHUB_API_BASE_URL, http_clients) {
        Ok(revision) => {
            emit_curated_plugins_startup_sync_metric("http", "success");
            emit_curated_plugins_startup_sync_final_metric("http", "success");
            return Ok(revision);
        }
        Err(err) => err,
    };
    emit_curated_plugins_startup_sync_metric("http", "failure");
    if !http_err.can_fallback(refresh.deadline) {
        emit_curated_plugins_startup_sync_final_metric("http", "failure");
        return Err(http_err);
    }
    if refresh.starting_sha.is_some() {
        emit_curated_plugins_startup_sync_final_metric("http", "failure");
        warn!(
            error = %http_err,
            "GitHub HTTP sync failed for curated plugin sync; skipping export archive fallback because a local curated plugins snapshot already exists"
        );
        return Err(SyncError::Transport(format!(
            "git sync failed for curated plugin sync: {git_err}; GitHub HTTP sync failed for curated plugin sync: {http_err}; export archive fallback skipped because a local curated plugins snapshot already exists"
        )));
    }

    // Export is a lagging bootstrap source, never a refresh source. An older
    // process may have published while this attempt was staging.
    let local_revision = (|| {
        let _publication = lock_publication_until(refresh.home, false, refresh.deadline)?;
        committed_revision(refresh.home)
    })();
    match local_revision {
        Ok(None) => {}
        Ok(Some(revision)) => {
            emit_curated_plugins_startup_sync_final_metric("http", "failure");
            return Ok(revision);
        }
        Err(err) => {
            emit_curated_plugins_startup_sync_final_metric("http", "failure");
            return Err(err);
        }
    }

    warn!(
        error = %http_err,
        backup_archive_api_url = CURATED_PLUGINS_BACKUP_ARCHIVE_API_URL,
        "GitHub HTTP sync failed for curated plugin sync; falling back to export archive"
    );
    let result = sync_openai_plugins_repo_via_backup_archive(
        refresh,
        CURATED_PLUGINS_BACKUP_ARCHIVE_API_URL,
        http_clients,
    );
    let status = if result.is_ok() { "success" } else { "failure" };
    emit_curated_plugins_startup_sync_metric("export_archive", status);
    emit_curated_plugins_startup_sync_final_metric("export_archive", status);
    result.map_err(|export_err| {
        let detail = format!(
            "git sync failed for curated plugin sync: {git_err}; GitHub HTTP sync failed for curated plugin sync: {http_err}; export archive sync failed for curated plugin sync: {export_err}"
        );
        match export_err {
            SyncError::Transport(_) => SyncError::Transport(detail),
            SyncError::Archive(_) => SyncError::Archive(detail),
            SyncError::Local(_) => SyncError::Local(detail),
            SyncError::Deadline(_) => SyncError::Deadline(detail),
        }
    })
}

/// Exclusive snapshot authority shared by curated installs, cache refreshes, and publishers.
/// Acquire before cache-entry/config locks; never reacquire recursively.
pub(crate) fn lock_curated_plugins_startup_sync(codex_home: &Path) -> Result<File, String> {
    let file = open_curated_lock(codex_home, CURATED_PLUGINS_SYNC_LOCK_FILE, "sync")?;
    file.lock()
        .map_err(|err| format!("failed to lock curated plugins sync: {err}"))?;
    if curated_checkout_needs_restore(codex_home)? {
        let publication = open_curated_lock(codex_home, CURATED_PLUGINS_PUBLICATION_LOCK_FILE, "publication")?;
        publication.lock().map_err(|err| format!("failed to lock curated plugins publication: {err}"))?;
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
        .map_err(|err| format!("failed to lock curated plugins publication: {err}"))?;
    if !curated_checkout_needs_restore(codex_home)? {
        return Ok(file);
    }
    drop(file);
    let _snapshot = lock_curated_plugins_startup_sync(codex_home)?;
    let file = open_curated_lock(codex_home, CURATED_PLUGINS_PUBLICATION_LOCK_FILE, "publication")?;
    file.lock_shared()
        .map_err(|err| format!("failed to lock curated plugins publication: {err}"))?;
    Ok(file)
}

fn open_curated_lock(codex_home: &Path, relative: &str, context: &str) -> Result<File, String> {
    std::fs::create_dir_all(codex_home.join(".tmp"))
        .map_err(|err| format!("failed to create curated plugins {context} directory: {err}"))?;
    File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(codex_home.join(relative))
        .map_err(|err| format!("failed to open curated plugins {context} lock: {err}"))
}

fn try_lock(file: &File, write: bool, context: &str) -> Result<bool, SyncError> {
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

fn lock_publication_until(codex_home: &Path, write: bool, deadline: Deadline) -> Result<File, SyncError> {
    let file = open_curated_lock(codex_home, CURATED_PLUGINS_PUBLICATION_LOCK_FILE, "publication")
        .map_err(SyncError::Local)?;
    wait_for_lock(file, write, "publication", deadline)
}

fn lock_snapshot_until(codex_home: &Path, deadline: Deadline) -> Result<File, SyncError> {
    let file = open_curated_lock(codex_home, CURATED_PLUGINS_SYNC_LOCK_FILE, "sync")
        .map_err(SyncError::Local)?;
    wait_for_lock(file, true, "sync", deadline)
}

pub fn has_local_curated_plugins_snapshot(codex_home: &Path) -> bool {
    curated_plugins_repo_path(codex_home)
        .join(".agents/plugins/marketplace.json")
        .is_file()
        && codex_home.join(CURATED_PLUGINS_SHA_FILE).is_file()
}

fn prepare_curated_repo_parent_and_temp_dir(repo_path: &Path) -> Result<TempDir, String> {
    let Some(parent) = repo_path.parent() else {
        return Err(format!(
            "failed to determine curated plugins parent directory for {}",
            repo_path.display()
        ));
    };
    std::fs::create_dir_all(parent).map_err(|err| {
        format!(
            "failed to create curated plugins parent directory {}: {err}",
            parent.display()
        )
    })?;
    let clone_dir = tempfile::Builder::new()
        .prefix("plugins-clone-")
        .tempdir_in(parent)
        .map_err(|err| {
            format!(
                "failed to create temporary curated plugins directory in {}: {err}",
                parent.display()
            )
        })?;
    Ok(clone_dir)
}

fn remove_stale_curated_repo_temp_dirs(parent: &Path, deadline: Deadline) {
    if !deadline.has_time() {
        return;
    }
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(err) => {
            warn!(
                error = %err,
                parent = %parent.display(),
                "failed to list curated plugins temp directory parent for stale cleanup"
            );
            return;
        }
    };

    let mut entry_error_logged = false;
    let mut removals = 0;
    for entry in entries.take(CURATED_PLUGINS_STALE_SCAN_LIMIT) {
        if !deadline.has_time() || removals == CURATED_PLUGINS_STALE_DELETE_LIMIT {
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                if !entry_error_logged {
                    warn!(
                        error = %err,
                        parent = %parent.display(),
                        "curated plugins stale cleanup skipped unreadable directory entries"
                    );
                    entry_error_logged = true;
                }
                continue;
            }
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) => {
                warn!(
                    error = %err,
                    path = %entry.path().display(),
                    "failed to inspect curated plugins temp directory entry"
                );
                continue;
            }
        };
        if !file_type.is_dir() {
            continue;
        }

        let path = entry.path();
        let is_plugins_clone_dir = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("plugins-clone-"));
        if !is_plugins_clone_dir {
            continue;
        }

        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(err) => {
                warn!(
                    error = %err,
                    path = %path.display(),
                    "failed to read curated plugins temp directory metadata"
                );
                continue;
            }
        };
        let modified = match metadata.modified() {
            Ok(modified) => modified,
            Err(err) => {
                warn!(
                    error = %err,
                    path = %path.display(),
                    "failed to read curated plugins temp directory modification time"
                );
                continue;
            }
        };
        let age = match modified.elapsed() {
            Ok(age) => age,
            Err(err) => {
                warn!(
                    error = %err,
                    path = %path.display(),
                    "failed to compute curated plugins temp directory age"
                );
                continue;
            }
        };
        if age < CURATED_PLUGINS_STALE_TEMP_DIR_MAX_AGE {
            continue;
        }

        if !deadline.has_time() {
            break;
        }
        // An individual recursive deletion is synchronous and can overrun.
        removals += 1;
        if let Err(err) = std::fs::remove_dir_all(&path) {
            warn!(
                error = %err,
                path = %path.display(),
                "failed to remove stale curated plugins temp directory"
            );
        }
    }
}

fn emit_curated_plugins_startup_sync_metric(transport: &'static str, status: &'static str) {
    emit_curated_plugins_startup_sync_counter(
        CURATED_PLUGINS_STARTUP_SYNC_METRIC,
        transport,
        status,
    );
}

fn emit_curated_plugins_startup_sync_final_metric(transport: &'static str, status: &'static str) {
    emit_curated_plugins_startup_sync_counter(
        CURATED_PLUGINS_STARTUP_SYNC_FINAL_METRIC,
        transport,
        status,
    );
}

fn emit_curated_plugins_startup_sync_counter(
    metric_name: &str,
    transport: &'static str,
    status: &'static str,
) {
    let Some(metrics) = codex_otel::global() else {
        return;
    };
    let tags = [("transport", transport), ("status", status)];
    let _ = metrics.counter(metric_name, /*inc*/ 1, &tags);
}

fn marketplace_manifest_present(repo_path: &Path) -> Result<bool, SyncError> {
    let manifest_path = repo_path.join(".agents/plugins/marketplace.json");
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
fn committed_revision(codex_home: &Path) -> Result<Option<String>, SyncError> {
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

fn ensure_marketplace_manifest_exists(repo_path: &Path) -> Result<(), SyncError> {
    if marketplace_manifest_present(repo_path)? {
        return Ok(());
    }
    Err(SyncError::Archive(format!(
        "curated plugins archive missing or has an invalid marketplace manifest at {}",
        repo_path.join(".agents/plugins/marketplace.json").display()
    )))
}

fn activate_curated_repo(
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
        SyncError::Local(format!(
            "failed to determine curated plugins parent directory for {}",
            repo_path.display()
        ))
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
            warn!("could not retire previous curated checkout; retained for next refresh: {err}");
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
fn recover_and_read_committed_revision(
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

fn stage_curated_plugins_sha(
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

fn publish_curated_plugins_sha(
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
