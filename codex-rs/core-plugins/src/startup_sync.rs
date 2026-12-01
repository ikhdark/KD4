use std::cell::Cell;
use std::fs::File;
use std::fs::TryLockError;
use std::future::Future;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_http_client::RouteAwareClientPool;
use codex_http_client::RouteAwareRequestBuilder;
use codex_otel::CURATED_PLUGINS_STARTUP_SYNC_FINAL_METRIC;
use codex_otel::CURATED_PLUGINS_STARTUP_SYNC_METRIC;
use serde::Deserialize;
use tempfile::TempDir;
use tracing::warn;
use zip::ZipArchive;

use codex_login::default_client::create_client_pool_without_request_logging;

const GITHUB_API_BASE_URL: &str = "https://api.github.com";
const GITHUB_API_ACCEPT_HEADER: &str = "application/vnd.github+json";
const GITHUB_API_VERSION_HEADER: &str = "2022-11-28";
const CURATED_PLUGINS_BACKUP_ARCHIVE_API_URL: &str =
    "https://chatgpt.com/backend-api/plugins/export/curated";
const OPENAI_PLUGINS_OWNER: &str = "openai";
const OPENAI_PLUGINS_REPO: &str = "plugins";
const OPENAI_PLUGINS_GIT_URL: &str = "https://github.com/openai/plugins.git";
const CURATED_PLUGINS_FETCH_REF: &str = "refs/codex/curated-sync";
const CURATED_PLUGINS_RELATIVE_DIR: &str = ".tmp/plugins";
const CURATED_PLUGINS_SHA_FILE: &str = ".tmp/plugins.sha";
const CURATED_PLUGINS_REFRESH_LOCK_FILE: &str = ".tmp/plugins.refresh.lock";
const CURATED_PLUGINS_SYNC_LOCK_FILE: &str = ".tmp/plugins.sync.lock";
const CURATED_PLUGINS_PUBLICATION_LOCK_FILE: &str = ".tmp/plugins.publication.lock";
const CURATED_PLUGINS_BACKUP_ARCHIVE_FALLBACK_VERSION: &str = "export-backup";
const CURATED_PLUGINS_REFRESH_BUDGET: Duration = Duration::from_secs(60);
const CURATED_PLUGINS_BOOTSTRAP_BUDGET: Duration = Duration::from_secs(120);
const CURATED_PLUGINS_LOCK_POLL_INTERVAL: Duration = Duration::from_millis(100);
const CURATED_PLUGINS_STALE_SCAN_LIMIT: usize = 256;
const CURATED_PLUGINS_STALE_DELETE_LIMIT: usize = 2;
const CURATED_PLUGINS_GIT_TIMEOUT: Duration = Duration::from_secs(30);
const CURATED_PLUGINS_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const CURATED_PLUGINS_BACKUP_ARCHIVE_TIMEOUT: Duration = Duration::from_secs(30);
const CURATED_PLUGINS_MAX_ARCHIVE_BYTES: usize = 50 * 1024 * 1024;
const CURATED_PLUGINS_MAX_EXTRACTED_BYTES: u64 = 250 * 1024 * 1024;
const CURATED_PLUGINS_MAX_ARCHIVE_ENTRIES: usize = 20_000;
const COMMAND_MAX_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;
const COMMAND_INITIAL_POLL_INTERVAL: Duration = Duration::from_millis(1);
const COMMAND_MAX_POLL_INTERVAL: Duration = Duration::from_millis(100);
// Keep this comfortably above a normal sync attempt so we do not race another Codex process.
const CURATED_PLUGINS_STALE_TEMP_DIR_MAX_AGE: Duration = Duration::from_secs(10 * 60);
// These variables can redirect Git away from the repository selected by `-C`,
// or inject command-scoped configuration into the sync commands.
pub(crate) const REPOSITORY_LOCAL_GIT_ENVIRONMENT_VARIABLES: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

#[derive(Debug, Deserialize)]
struct GitHubRepositorySummary {
    default_branch: String,
}

#[derive(Debug, Deserialize)]
struct GitHubGitRefSummary {
    object: GitHubGitRefObject,
}

#[derive(Debug, Deserialize)]
struct GitHubGitRefObject {
    sha: String,
}

#[derive(Debug, Deserialize)]
struct CuratedPluginsBackupArchiveResponse {
    download_url: String,
}

pub fn curated_plugins_repo_path(codex_home: &Path) -> PathBuf {
    codex_home.join(CURATED_PLUGINS_RELATIVE_DIR)
}

pub fn curated_plugins_api_marketplace_path(codex_home: &Path) -> PathBuf {
    curated_plugins_repo_path(codex_home).join(".agents/plugins/api_marketplace.json")
}

pub fn read_curated_plugins_sha(codex_home: &Path) -> Option<String> {
    read_sha_file(curated_plugins_sha_path(codex_home).as_path())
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

    let starting_sha = {
        let _publication = lock_publication_until(codex_home, false, refresh_deadline)?;
        committed_revision(codex_home)?
    };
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
            let _publication = wait_for_lock(publication, false, "publication", deadline)?;
            return committed_revision(codex_home)?.ok_or_else(|| {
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
    Ok(file)
}

/// Short-lived catalog read lease; independent of the refresh gate and snapshot lock.
/// Acquire only on a blocking thread. Readers never acquire the snapshot lock
/// while holding this lease; publishers always take the snapshot lock first.
pub(crate) fn lock_curated_plugins_catalog(codex_home: &Path) -> Result<File, String> {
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

fn sync_openai_plugins_repo_via_git(
    refresh: &Refresh<'_>,
    git_binary: &Path,
) -> Result<String, SyncError> {
    let repo_path = curated_plugins_repo_path(refresh.home);
    let sha_path = curated_plugins_sha_path(refresh.home);
    let remote_sha = git_ls_remote_head_sha(git_binary, refresh.deadline)?;
    let local_git_head = {
        let _publication = lock_publication_until(refresh.home, false, refresh.deadline)?;
        let current_sha = committed_revision(refresh.home)?;
        if !repo_path.join(".git").is_dir() {
            if current_sha.as_deref() == Some(remote_sha.as_str()) {
                // A committed ZIP at this revision needs no Git metadata migration.
                return Ok(remote_sha);
            }
            None
        } else {
            match git_head_sha(&repo_path, git_binary, refresh.deadline) {
                Ok(head) if head == remote_sha && marketplace_manifest_present(&repo_path)? => {
                    if current_sha.as_deref() == Some(remote_sha.as_str()) {
                        return Ok(remote_sha);
                    }
                    drop(_publication);
                    return repair_curated_git_revision(refresh, &sha_path, remote_sha);
                }
                Ok(head) => Some(head),
                Err(SyncError::Transport(_)) => None,
                Err(err) => return Err(err),
            }
        }
    };

    let staged_repo_dir = refresh.prepare_staging(&repo_path)?;
    run_staging_git(
        staged_repo_dir.path(),
        git_binary,
        &["init"],
        "git init curated plugins repo",
        refresh.deadline,
    )?;

    if local_git_head.is_some() {
        let _publication = lock_publication_until(refresh.home, false, refresh.deadline)?;
        if let Some(sha) = refresh.superseding_revision()? {
            return Ok(sha);
        }
        // Reuse the prior commit for negotiation without modifying the live checkout.
        fetch_curated_plugins_commit_from(
            staged_repo_dir.path(),
            &repo_path,
            "HEAD",
            git_binary,
            "git seed curated plugins staging checkout",
            refresh.deadline,
        )?;
    }
    fetch_curated_plugins_commit_from(
        staged_repo_dir.path(),
        OPENAI_PLUGINS_GIT_URL.as_ref(),
        &remote_sha,
        git_binary,
        "git fetch curated plugins repo",
        refresh.deadline,
    )?;

    run_staging_git(
        staged_repo_dir.path(),
        git_binary,
        &["reset", "--hard", CURATED_PLUGINS_FETCH_REF],
        "git reset curated plugins repo",
        refresh.deadline,
    )?;
    run_staging_git(
        staged_repo_dir.path(),
        git_binary,
        &["clean", "-fdx"],
        "git clean curated plugins repo",
        refresh.deadline,
    )?;
    let fetched_sha = git_head_sha(staged_repo_dir.path(), git_binary, refresh.deadline)?;
    if fetched_sha != remote_sha {
        return Err(SyncError::Transport(format!(
            "curated plugins fetch HEAD mismatch: expected {remote_sha}, got {fetched_sha}"
        )));
    }

    ensure_marketplace_manifest_exists(staged_repo_dir.path())?;
    activate_curated_repo(refresh, staged_repo_dir, &remote_sha)
}

fn repair_curated_git_revision(
    refresh: &Refresh<'_>,
    sha_path: &Path,
    revision: String,
) -> Result<String, SyncError> {
    refresh.deadline.remaining("preparing the curated plugins revision repair")?;
    let staged_sha = stage_curated_plugins_sha(sha_path, &revision).map_err(SyncError::Local)?;
    let _snapshot = lock_snapshot_until(refresh.home, refresh.deadline)?;
    let _publication = lock_publication_until(refresh.home, true, refresh.deadline)?;
    if let Some(sha) = refresh.superseding_revision()? {
        return Ok(sha);
    }
    refresh.deadline.remaining("committing the curated plugins revision repair")?;
    publish_curated_plugins_sha(staged_sha, sha_path).map_err(SyncError::Local)?;
    Ok(revision)
}

fn fetch_curated_plugins_commit_from(
    repo_path: &Path,
    source: &Path,
    source_revision: &str,
    git_binary: &Path,
    context: &str,
    deadline: Deadline,
) -> Result<(), SyncError> {
    let fetch_refspec = format!("+{source_revision}:{CURATED_PLUGINS_FETCH_REF}");
    let mut command = git_command(git_binary);
    command
        .arg("-C")
        .arg(repo_path)
        .args(["fetch", "--depth", "1", "--no-tags"])
        .arg(source)
        .arg(fetch_refspec);
    run_curated_git(&mut command, context, deadline, false).map(|_| ())
}

fn run_staging_git(
    repo_path: &Path,
    git_binary: &Path,
    args: &[&str],
    context: &str,
    deadline: Deadline,
) -> Result<(), SyncError> {
    let mut command = git_command(git_binary);
    command.arg("-C").arg(repo_path).args(args);
    run_curated_git(&mut command, context, deadline, true).map(|_| ())
}

fn run_curated_git(
    command: &mut Command,
    context: &str,
    deadline: Deadline,
    local_checkout: bool,
) -> Result<Output, SyncError> {
    deadline.remaining(context)?;
    // Git only exposes a status and diagnostic for a failed fetch, which both
    // uses the network and writes local objects. Recognize explicit local failures.
    command.env("LC_ALL", "C");
    let output = run_git_command(command, context, CURATED_PLUGINS_GIT_TIMEOUT, Some(deadline))?;
    deadline.remaining(context)?;
    ensure_git_success(&output, context).map_err(|err| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let storage_failure = stderr.lines().any(|line| {
            (line.starts_with("error: ") || line.starts_with("fatal: "))
                && (line.contains("No space left on device")
                    || line.contains("Disk quota exceeded")
                    || line.contains("Read-only file system")
                    || (line.contains("Permission denied")
                        && (line.contains("index file")
                            || line.contains("'.git/")
                            || line.contains("object database")
                            || line.contains("lock file"))))
        });
        if local_checkout || storage_failure {
            SyncError::Local(err)
        } else {
            SyncError::Transport(err)
        }
    })?;
    Ok(output)
}

fn sync_openai_plugins_repo_via_http(
    refresh: &Refresh<'_>,
    api_base_url: &str,
    http_clients: &RouteAwareClientPool,
) -> Result<String, SyncError> {
    let repo_path = curated_plugins_repo_path(refresh.home);
    let runtime = curated_sync_runtime(refresh.deadline)?;
    let remote_sha = run_curated_http(
        &runtime,
        refresh.deadline,
        "looking up the curated plugins revision",
        fetch_curated_repo_remote_sha(http_clients, api_base_url, refresh.deadline),
    )?;
    {
        let _publication = lock_publication_until(refresh.home, false, refresh.deadline)?;
        if committed_revision(refresh.home)?.as_deref() == Some(remote_sha.as_str()) {
            return Ok(remote_sha);
        }
    }

    let staged_repo_dir = refresh.prepare_staging(&repo_path)?;
    let zipball_bytes = run_curated_http(
        &runtime,
        refresh.deadline,
        "downloading the curated plugins archive",
        async {
            fetch_curated_repo_zipball(http_clients, api_base_url, &remote_sha)
                .await
                .map_err(SyncError::Transport)
        },
    )?;
    extract_zipball_to_dir(&zipball_bytes, staged_repo_dir.path(), refresh.deadline)?;
    ensure_marketplace_manifest_exists(staged_repo_dir.path())?;
    activate_curated_repo(refresh, staged_repo_dir, &remote_sha)
}

fn sync_openai_plugins_repo_via_backup_archive(
    refresh: &Refresh<'_>,
    backup_archive_api_url: &str,
    http_clients: &RouteAwareClientPool,
) -> Result<String, SyncError> {
    let repo_path = curated_plugins_repo_path(refresh.home);
    let runtime = curated_sync_runtime(refresh.deadline)?;
    let staged_repo_dir = refresh.prepare_staging(&repo_path)?;
    let zipball_bytes = run_curated_http(
        &runtime,
        refresh.deadline,
        "downloading the curated plugins export archive",
        fetch_curated_repo_backup_archive_zip(backup_archive_api_url, http_clients, refresh.deadline),
    )?;
    extract_zipball_to_dir(&zipball_bytes, staged_repo_dir.path(), refresh.deadline)?;
    ensure_marketplace_manifest_exists(staged_repo_dir.path())?;
    refresh.deadline.remaining("reading the curated plugins export revision")?;
    let export_version = read_extracted_backup_archive_git_sha(staged_repo_dir.path())
        .map_err(SyncError::Archive)?
        .unwrap_or_else(|| CURATED_PLUGINS_BACKUP_ARCHIVE_FALLBACK_VERSION.to_string());
    activate_curated_repo(refresh, staged_repo_dir, &export_version)
}

fn curated_sync_runtime(deadline: Deadline) -> Result<tokio::runtime::Runtime, SyncError> {
    deadline.remaining("preparing the curated plugins HTTP runtime")?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| SyncError::Local(format!("failed to create curated plugins sync runtime: {err}")))
}

fn run_curated_http<T>(
    runtime: &tokio::runtime::Runtime,
    deadline: Deadline,
    context: &str,
    work: impl Future<Output = Result<T, SyncError>>,
) -> Result<T, SyncError> {
    let result = runtime.block_on(async {
        let remaining = deadline.remaining(context)?;
        tokio::time::timeout(remaining, work)
            .await
            .map_err(|_| SyncError::deadline(context))?
    });
    deadline.remaining(context)?;
    result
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
        Ok(metadata) => Ok(metadata.is_file()),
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
    let sha_path = curated_plugins_sha_path(codex_home);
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
        "curated plugins archive missing marketplace manifest at {}",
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
    let staged_sha = stage_curated_plugins_sha(&sha_path, revision).map_err(SyncError::Local)?;
    let parent = repo_path.parent().ok_or_else(|| {
        SyncError::Local(format!(
            "failed to determine curated plugins parent directory for {}",
            repo_path.display()
        ))
    })?;
    let mut backup_dir = None;
    {
        let _snapshot = lock_snapshot_until(refresh.home, refresh.deadline)?;
        if repo_path.exists() {
            backup_dir = Some(
                tempfile::Builder::new()
                    .prefix("plugins-backup-")
                    .tempdir_in(parent)
                    .map_err(|err| {
                        SyncError::Local(format!(
                            "failed to create curated plugins backup directory in {}: {err}",
                            parent.display()
                        ))
                    })?,
            );
        }

        let _publication = lock_publication_until(refresh.home, true, refresh.deadline)?;
        if let Some(sha) = refresh.superseding_revision()? {
            return Ok(sha);
        }
        refresh.deadline.remaining("publishing curated plugins")?;
        // After the first rename, finish publication or rollback even if the budget expires.
        replace_curated_repo(
            &repo_path,
            staged_repo_dir.path(),
            &mut backup_dir,
            || publish_curated_plugins_sha(staged_sha, &sha_path),
        )
        .map_err(SyncError::Local)?;
    }

    // Contenders and readers can use the committed snapshot during recursive cleanup.
    drop(backup_dir);
    Ok(revision.to_string())
}

fn replace_curated_repo(
    repo_path: &Path,
    staged_repo_path: &Path,
    backup_dir: &mut Option<TempDir>,
    publish_revision: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if let Some(backup) = backup_dir.as_ref() {
        let backup_repo_path = backup.path().join("repo");

        std::fs::rename(repo_path, &backup_repo_path).map_err(|err| {
            format!(
                "failed to move previous curated plugins repo out of the way at {}: {err}",
                repo_path.display()
            )
        })?;

        if let Err(err) = std::fs::rename(staged_repo_path, repo_path) {
            let rollback_result = std::fs::rename(&backup_repo_path, repo_path);
            return match rollback_result {
                Ok(()) => Err(format!(
                    "failed to activate new curated plugins repo at {}: {err}",
                    repo_path.display()
                )),
                Err(rollback_err) => {
                    let backup_path = backup_dir
                        .take()
                        .expect("previous checkout has a backup directory")
                        .keep()
                        .join("repo");
                    Err(format!(
                        "failed to activate new curated plugins repo at {}: {err}; failed to restore previous repo (left at {}): {rollback_err}",
                        repo_path.display(),
                        backup_path.display()
                    ))
                }
            };
        }

        // Retain the previous checkout until its replacement revision is also
        // published. Failed publication must not leave new files under an old SHA.
        if let Err(err) = publish_revision() {
            let rollback_result = std::fs::rename(repo_path, staged_repo_path)
                .and_then(|()| std::fs::rename(&backup_repo_path, repo_path));
            return match rollback_result {
                Ok(()) => Err(err),
                Err(rollback_err) => {
                    let backup_path = backup_dir
                        .take()
                        .expect("previous checkout has a backup directory")
                        .keep()
                        .join("repo");
                    Err(format!(
                        "{err}; failed to restore previous curated plugins repo at {} (left at {}): {rollback_err}",
                        repo_path.display(),
                        backup_path.display()
                    ))
                }
            };
        }
    } else {
        std::fs::rename(staged_repo_path, repo_path).map_err(|err| {
            format!(
                "failed to activate curated plugins repo at {}: {err}",
                repo_path.display()
            )
        })?;
        if let Err(err) = publish_revision() {
            return match std::fs::rename(repo_path, staged_repo_path) {
                Ok(()) => Err(err),
                Err(rollback_err) => Err(format!(
                    "{err}; failed to remove unpublished curated plugins repo at {}: {rollback_err}",
                    repo_path.display()
                )),
            };
        }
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

fn git_ls_remote_head_sha(git_binary: &Path, deadline: Deadline) -> Result<String, SyncError> {
    let mut command = git_command(git_binary);
    command.arg("ls-remote").arg(OPENAI_PLUGINS_GIT_URL).arg("HEAD");
    let output = run_curated_git(&mut command, "git ls-remote curated plugins repo", deadline, false)?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(first_line) = stdout.lines().next() else {
        return Err(SyncError::Transport(
            "git ls-remote returned empty output for curated plugins repo".to_string(),
        ));
    };
    let Some((sha, _)) = first_line.split_once('\t') else {
        return Err(SyncError::Transport(format!(
            "unexpected git ls-remote output for curated plugins repo: {first_line}"
        )));
    };
    if sha.is_empty() {
        return Err(SyncError::Transport(
            "git ls-remote returned empty sha for curated plugins repo".to_string(),
        ));
    }
    Ok(sha.to_string())
}

fn git_head_sha(repo_path: &Path, git_binary: &Path, deadline: Deadline) -> Result<String, SyncError> {
    let output = run_curated_git(
        git_command(git_binary)
            .arg("-C")
            .arg(repo_path)
            .arg("rev-parse")
            .arg("HEAD"),
        &format!("git rev-parse HEAD in {}", repo_path.display()),
        deadline,
        false,
    )?;

    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.is_empty() {
        return Err(SyncError::Transport(format!(
            "git rev-parse HEAD returned empty output in {}",
            repo_path.display()
        )));
    }
    Ok(sha)
}

fn git_command(git_binary: &Path) -> Command {
    let mut command = Command::new(git_binary);
    command.env("GIT_OPTIONAL_LOCKS", "0");
    for name in REPOSITORY_LOCAL_GIT_ENVIRONMENT_VARIABLES {
        command.env_remove(name);
    }
    command
}

// Retain process-tree ownership until every error path has terminated and reaped
// the root. Unix polling must leave the exited root unreaped: its identity pins
// the process-group ID through output handling and failure cleanup. Successful
// commands may intentionally leave a Git daemon running.
struct GitChild {
    child: std::process::Child,
    #[cfg(windows)]
    managed: codex_utils_pty::ManagedRootProcess,
    completed: bool,
}

impl GitChild {
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        #[cfg(unix)]
        {
            let result = poll_git_exit_without_reaping(self.child.id());
            if result
                .as_ref()
                .is_err_and(|error| error.raw_os_error() == Some(libc::ECHILD))
            {
                // Another reaper has already removed our child. Its numeric ID
                // no longer establishes ownership of a process group.
                self.completed = true;
            }
            result
        }
        #[cfg(not(unix))]
        self.child.try_wait()
    }
}

#[cfg(unix)]
fn poll_git_exit_without_reaping(pid: u32) -> std::io::Result<Option<std::process::ExitStatus>> {
    use std::os::unix::process::ExitStatusExt;

    // SAFETY: zero initialization is valid for siginfo_t; waitid receives a
    // writable buffer and the PID of our owned child. WNOWAIT retains it for
    // the eventual std::process::Child::wait, rather than consuming ownership.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: info is writable and pid names this owner's child. WNOWAIT
    // observes termination without releasing the root's process identity.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result == -1 {
        let error = std::io::Error::last_os_error();
        return if error.kind() == std::io::ErrorKind::Interrupted {
            Ok(None)
        } else {
            Err(error)
        };
    }
    // SAFETY: successful waitid initializes these SIGCHLD fields, and the
    // zero PID denotes that WNOHANG found no exited child.
    if unsafe { info.si_pid() } == 0 {
        return Ok(None);
    }
    // SAFETY: a nonzero SIGCHLD PID from successful waitid makes si_status valid.
    let status = unsafe { info.si_status() };
    // ExitStatusExt uses the platform's waitpid encoding: normal exit occupies
    // the high byte, signal termination the low byte, and bit 7 marks a core dump.
    let raw = match info.si_code {
        libc::CLD_EXITED => status << 8,
        libc::CLD_KILLED => status,
        libc::CLD_DUMPED => status | 0x80,
        code => {
            return Err(std::io::Error::other(format!(
                "unexpected child exit code {code}"
            )));
        }
    };
    Ok(Some(std::process::ExitStatus::from_raw(raw)))
}

impl Drop for GitChild {
    fn drop(&mut self) {
        if !self.completed {
            #[cfg(windows)]
            let _ = self.managed.terminate();
            #[cfg(unix)]
            let _ = codex_utils_pty::process_group::kill_process_group(self.child.id());
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// When `run_git_command_with_timeout` next checks the child for exit and output growth.
///
/// Helper commands such as `rev-parse` usually exit well inside one maximum interval, so checks
/// back off from a short first delay. They still land on every multiple of the maximum interval,
/// so no command is observed later than with fixed-interval polling.
struct CommandPollSchedule {
    backoff: Duration,
    next_fixed_poll: Duration,
}

impl CommandPollSchedule {
    fn new() -> Self {
        Self {
            backoff: COMMAND_INITIAL_POLL_INTERVAL,
            next_fixed_poll: COMMAND_MAX_POLL_INTERVAL,
        }
    }

    fn delay_after(&mut self, elapsed: Duration) -> Duration {
        while self.next_fixed_poll <= elapsed {
            self.next_fixed_poll += COMMAND_MAX_POLL_INTERVAL;
        }
        let delay = self.backoff.min(self.next_fixed_poll - elapsed);
        self.backoff = self
            .backoff
            .saturating_mul(2)
            .min(COMMAND_MAX_POLL_INTERVAL);
        delay
    }
}

pub(crate) fn run_git_command_with_timeout(
    command: &mut Command,
    context: &str,
    timeout: Duration,
) -> Result<Output, String> {
    run_git_command(command, context, timeout, None).map_err(|err| err.to_string())
}

fn run_git_command(
    command: &mut Command,
    context: &str,
    timeout: Duration,
    deadline: Option<Deadline>,
) -> Result<Output, SyncError> {
    // Pipes cannot be collected only after try_wait: Git may fill a pipe before
    // exiting, and descendants may retain its write end after timeout. Temporary
    // files let the synchronous caller poll without either kind of pipe wait.
    let capture = || {
        tempfile::NamedTempFile::new().map_err(|err| SyncError::Local(format!("failed to capture {context}: {err}")))
    };
    let stdout = capture()?;
    let stderr = capture()?;
    command
        .stdin(Stdio::null())
        .stdout(
            stdout
                .as_file()
                .try_clone()
                .map_err(|err| SyncError::Local(format!("failed to capture {context}: {err}")))?,
        )
        .stderr(
            stderr
                .as_file()
                .try_clone()
                .map_err(|err| SyncError::Local(format!("failed to capture {context}: {err}")))?,
        );
    #[cfg(windows)]
    let managed = {
        use std::os::windows::process::CommandExt;
        let managed = codex_utils_pty::ManagedRootProcess::reserve()
            .map_err(|err| SyncError::Local(format!("failed to contain {context}: {err}")))?;
        managed
            .require_descendant_containment()
            .map_err(|err| SyncError::Local(format!("failed to contain {context}: {err}")))?;
        command.creation_flags(codex_utils_pty::WINDOWS_CREATE_SUSPENDED | 0x08000000);
        managed
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    if let Some(deadline) = deadline {
        deadline.remaining(context)?;
    }
    let child = command
        .spawn()
        .map_err(|err| SyncError::Transport(format!("failed to run {context}: {err}")))?;
    let mut child = GitChild {
        child,
        #[cfg(windows)]
        managed,
        completed: false,
    };
    #[cfg(windows)]
    child
        .managed
        .attach_and_resume(child.child.id())
        .map_err(|err| SyncError::Local(format!("failed to contain {context}: {err}")))?;
    let start = Instant::now();
    let timeout = deadline.map_or(timeout, |deadline| {
        timeout.min(deadline.0.saturating_duration_since(start))
    });
    let mut poll_schedule = CommandPollSchedule::new();
    let status = loop {
        for (stream, capture) in [("stdout", &stdout), ("stderr", &stderr)] {
            let extent = capture
                .as_file()
                .metadata()
                .map_err(|err| SyncError::Local(format!("failed to inspect {context} {stream}: {err}")))?
                .len();
            if extent > COMMAND_MAX_OUTPUT_BYTES {
                return Err(SyncError::Transport(format!(
                    "{context} {stream} output is {extent} bytes, exceeding the {COMMAND_MAX_OUTPUT_BYTES}-byte limit"
                )));
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(err) => return Err(SyncError::Local(format!("failed to poll {context}: {err}"))),
        }
        if start.elapsed() >= timeout {
            drop(child);
            let bytes = read_captured_output(&stderr, false)
                .map_err(|err| SyncError::Local(format!("failed to read {context} output: {err}")))?;
            let stderr = String::from_utf8_lossy(&bytes);
            let stderr = stderr.trim();
            return if stderr.is_empty() {
                Err(SyncError::Transport(format!(
                    "{context} timed out after {}s",
                    timeout.as_secs()
                )))
            } else {
                Err(SyncError::Transport(format!(
                    "{context} timed out after {}s: {stderr}",
                    timeout.as_secs()
                )))
            };
        }
        let elapsed = start.elapsed();
        std::thread::sleep(
            poll_schedule
                .delay_after(elapsed)
                .min(timeout.saturating_sub(elapsed)),
        );
    };
    let output = Output {
        status,
        stdout: read_captured_output(&stdout, status.success())
            .map_err(|err| SyncError::Local(format!("failed to read {context} stdout: {err}")))?,
        stderr: read_captured_output(&stderr, status.success())
            .map_err(|err| SyncError::Local(format!("failed to read {context} stderr: {err}")))?,
    };
    if output.status.success() {
        #[cfg(windows)]
        child
            .managed
            .preserve_descendants()
            .map_err(|err| SyncError::Local(format!("failed to release {context}: {err}")))?;
        child.completed = true;
        // Successful output handling transfers descendant ownership. Disarm
        // numeric group cleanup before the operation that releases the root ID.
        #[cfg(unix)]
        child
            .child
            .wait()
            .map_err(|err| SyncError::Local(format!("failed to reap {context}: {err}")))?;
    }
    Ok(output)
}

fn read_captured_output(
    file: &tempfile::NamedTempFile,
    require_complete: bool,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read;

    let extent = file.as_file().metadata()?.len();
    if require_complete && extent > COMMAND_MAX_OUTPUT_BYTES {
        return Err(std::io::Error::other(format!(
            "command output is {extent} bytes, exceeding the {COMMAND_MAX_OUTPUT_BYTES}-byte limit"
        )));
    }
    // Reopening provides an independent cursor on both Windows and Unix.
    // Read only this extent even if a successful helper continues writing.
    let extent = extent.min(COMMAND_MAX_OUTPUT_BYTES);
    let mut bytes = Vec::with_capacity(extent as usize);
    file.reopen()?.take(extent).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != extent {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "command capture shortened",
        ));
    }
    Ok(bytes)
}

fn ensure_git_success(output: &Output, context: &str) -> Result<(), String> {
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if stderr.is_empty() {
        Err(format!("{context} failed with status {}", output.status))
    } else {
        Err(format!(
            "{context} failed with status {}: {stderr}",
            output.status
        ))
    }
}

async fn fetch_curated_repo_remote_sha(
    http_clients: &RouteAwareClientPool,
    api_base_url: &str,
    deadline: Deadline,
) -> Result<String, SyncError> {
    let api_base_url = api_base_url.trim_end_matches('/');
    let repo_url = format!("{api_base_url}/repos/{OPENAI_PLUGINS_OWNER}/{OPENAI_PLUGINS_REPO}");
    let repo_body = fetch_github_text(http_clients, &repo_url, "get curated plugins repository")
        .await
        .map_err(SyncError::Transport)?;
    let repo_summary: GitHubRepositorySummary =
        serde_json::from_str(&repo_body).map_err(|err| {
            SyncError::Transport(format!(
                "failed to parse curated plugins repository response from {repo_url}: {err}"
            ))
        })?;
    if repo_summary.default_branch.is_empty() {
        return Err(SyncError::Transport(format!(
            "curated plugins repository response from {repo_url} did not include a default branch"
        )));
    }

    deadline.remaining("looking up the curated plugins HEAD ref")?;
    let git_ref_url = format!("{repo_url}/git/ref/heads/{}", repo_summary.default_branch);
    let git_ref_body = fetch_github_text(http_clients, &git_ref_url, "get curated plugins HEAD ref")
        .await
        .map_err(SyncError::Transport)?;
    let git_ref: GitHubGitRefSummary = serde_json::from_str(&git_ref_body).map_err(|err| {
        SyncError::Transport(format!(
            "failed to parse curated plugins ref response from {git_ref_url}: {err}"
        ))
    })?;
    if git_ref.object.sha.is_empty() {
        return Err(SyncError::Transport(format!(
            "curated plugins ref response from {git_ref_url} did not include a HEAD sha"
        )));
    }

    Ok(git_ref.object.sha)
}

async fn fetch_curated_repo_zipball(
    http_clients: &RouteAwareClientPool,
    api_base_url: &str,
    remote_sha: &str,
) -> Result<Vec<u8>, String> {
    let api_base_url = api_base_url.trim_end_matches('/');
    let repo_url = format!("{api_base_url}/repos/{OPENAI_PLUGINS_OWNER}/{OPENAI_PLUGINS_REPO}");
    let zipball_url = format!("{repo_url}/zipball/{remote_sha}");
    fetch_github_bytes(
        http_clients,
        &zipball_url,
        "download curated plugins archive",
    )
    .await
}

async fn fetch_curated_repo_backup_archive_zip(
    backup_archive_api_url: &str,
    http_clients: &RouteAwareClientPool,
    deadline: Deadline,
) -> Result<Vec<u8>, SyncError> {
    let export_body = fetch_public_text(
        http_clients,
        backup_archive_api_url,
        "get curated plugins export archive metadata",
    )
    .await
    .map_err(SyncError::Transport)?;
    let export_response: CuratedPluginsBackupArchiveResponse = serde_json::from_str(&export_body)
        .map_err(|err| {
            SyncError::Transport(format!(
                "failed to parse curated plugins backup archive response from {backup_archive_api_url}: {err}"
            ))
        })?;
    if export_response.download_url.is_empty() {
        return Err(SyncError::Transport(format!(
            "curated plugins backup archive response from {backup_archive_api_url} did not include a download URL"
        )));
    }

    deadline.remaining("downloading the curated plugins export archive")?;
    fetch_public_bytes(
        http_clients,
        &export_response.download_url,
        "download curated plugins export archive",
    )
    .await
    .map_err(SyncError::Transport)
}

fn read_extracted_backup_archive_git_sha(repo_path: &Path) -> Result<Option<String>, String> {
    let git_dir = repo_path.join(".git");
    if !git_dir.is_dir() {
        return Ok(None);
    }

    let head_path = git_dir.join("HEAD");
    let head = std::fs::read_to_string(&head_path).map_err(|err| {
        format!(
            "failed to read curated plugins backup archive git HEAD {}: {err}",
            head_path.display()
        )
    })?;
    let head = head.trim();
    if head.is_empty() {
        return Err(format!(
            "curated plugins backup archive git HEAD is empty at {}",
            head_path.display()
        ));
    }

    if let Some(reference) = head.strip_prefix("ref: ") {
        let reference = validate_backup_archive_git_ref(reference.trim())?;
        return read_git_ref_sha(&git_dir, reference).map(Some);
    }

    Ok(Some(head.to_string()))
}

fn validate_backup_archive_git_ref(reference: &str) -> Result<&str, String> {
    if !reference.starts_with("refs/") {
        return Err(format!(
            "curated plugins backup archive git ref must stay under refs/: {reference}"
        ));
    }

    let path = Path::new(reference);
    if path.is_absolute() {
        return Err(format!(
            "curated plugins backup archive git ref must be relative: {reference}"
        ));
    }

    for component in path.components() {
        match component {
            std::path::Component::Normal(_) => {}
            _ => {
                return Err(format!(
                    "curated plugins backup archive git ref contains invalid path components: {reference}"
                ));
            }
        }
    }

    Ok(reference)
}

fn read_git_ref_sha(git_dir: &Path, reference: &str) -> Result<String, String> {
    let ref_path = git_dir.join(reference);
    if let Ok(sha) = std::fs::read_to_string(&ref_path) {
        let sha = sha.trim();
        if sha.is_empty() {
            return Err(format!(
                "curated plugins backup archive git ref {reference} is empty at {}",
                ref_path.display()
            ));
        }
        return Ok(sha.to_string());
    }

    let packed_refs_path = git_dir.join("packed-refs");
    if let Ok(packed_refs) = std::fs::read_to_string(&packed_refs_path)
        && let Some(sha) = packed_refs.lines().find_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('^') {
                return None;
            }
            let (sha, candidate_ref) = trimmed.split_once(' ')?;
            (candidate_ref == reference).then_some(sha.to_string())
        })
    {
        return Ok(sha);
    }

    Err(format!(
        "failed to resolve curated plugins backup archive git ref {reference} from {}",
        git_dir.display()
    ))
}

async fn fetch_github_text(
    http_clients: &RouteAwareClientPool,
    url: &str,
    context: &str,
) -> Result<String, String> {
    let response = github_request(http_clients, url)
        .send()
        .await
        .map_err(|err| format!("failed to {context} from {url}: {err}"))?;
    let body =
        crate::remote::read_plugin_http_response(response, crate::remote::MAX_PLUGIN_JSON_BYTES)
            .await
            .map_err(|err| format!("failed to read {context} response from {url}: {err}"))?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

async fn fetch_github_bytes(
    http_clients: &RouteAwareClientPool,
    url: &str,
    context: &str,
) -> Result<Vec<u8>, String> {
    let response = github_request(http_clients, url)
        .send()
        .await
        .map_err(|err| format!("failed to {context} from {url}: {err}"))?;
    let body =
        crate::remote::read_plugin_http_response(response, CURATED_PLUGINS_MAX_ARCHIVE_BYTES)
            .await
            .map_err(|err| format!("failed to read {context} response from {url}: {err}"))?;
    Ok(body)
}

async fn fetch_public_text(
    http_clients: &RouteAwareClientPool,
    url: &str,
    context: &str,
) -> Result<String, String> {
    let response = http_clients
        .get(url)
        .timeout(CURATED_PLUGINS_BACKUP_ARCHIVE_TIMEOUT)
        .send()
        .await
        .map_err(|err| format!("failed to {context} from {url}: {err}"))?;
    let body =
        crate::remote::read_plugin_http_response(response, crate::remote::MAX_PLUGIN_JSON_BYTES)
            .await
            .map_err(|err| format!("failed to read {context} response from {url}: {err}"))?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

async fn fetch_public_bytes(
    http_clients: &RouteAwareClientPool,
    url: &str,
    context: &str,
) -> Result<Vec<u8>, String> {
    // The backend-supplied download URL is signed: apply the remote bundle URL policy to it and to
    // every redirect hop before that hop is routed or sent, and format only scheme://host.
    let allow_loopback_http = crate::remote_bundle::allow_test_loopback_http_bundle_downloads();
    let safe_url = crate::remote_bundle::safe_bundle_url(url);
    let parsed_url = url::Url::parse(url).map_err(|err| {
        format!("failed to {context}: backend returned an invalid download URL: {err}")
    })?;
    if !crate::remote_bundle::is_allowed_bundle_download_url(&parsed_url, allow_loopback_http) {
        return Err(format!(
            "failed to {context}: backend returned an unsupported download URL {safe_url}"
        ));
    }
    let response = http_clients
        .get(url)
        .timeout(CURATED_PLUGINS_BACKUP_ARCHIVE_TIMEOUT)
        .redirect_filter(move |hop| {
            crate::remote_bundle::is_allowed_bundle_download_url(hop, allow_loopback_http)
        })
        .send()
        .await
        .map_err(|err| format!("failed to {context} from {safe_url}: {}", err.without_url()))?;
    let body =
        crate::remote::read_plugin_http_response(response, CURATED_PLUGINS_MAX_ARCHIVE_BYTES)
            .await
            .map_err(|err| match err {
                // A server can echo the signed URL or its credentials in arbitrary body text.
                crate::remote::PluginHttpResponseError::Status { status, .. } => format!(
                    "failed to read {context} response from {safe_url}: HTTP status {status} [response body omitted]"
                ),
                err => format!("failed to read {context} response from {safe_url}: {err}"),
            })?;
    Ok(body)
}

fn github_request(http_clients: &RouteAwareClientPool, url: &str) -> RouteAwareRequestBuilder {
    http_clients
        .get(url)
        .timeout(CURATED_PLUGINS_HTTP_TIMEOUT)
        .header("accept", GITHUB_API_ACCEPT_HEADER)
        .header("x-github-api-version", GITHUB_API_VERSION_HEADER)
}

fn read_sha_file(sha_path: &Path) -> Option<String> {
    std::fs::read_to_string(sha_path)
        .ok()
        .map(|sha| sha.trim().to_string())
        .filter(|sha| !sha.is_empty())
}

fn extract_zipball_to_dir(
    bytes: &[u8],
    destination: &Path,
    deadline: Deadline,
) -> Result<(), SyncError> {
    use io::Read;
    use io::Write;

    deadline.remaining("opening the curated plugins archive")?;
    std::fs::create_dir_all(destination).map_err(|err| {
        SyncError::Local(format!(
            "failed to create curated plugins extraction directory {}: {err}",
            destination.display()
        ))
    })?;

    let cursor = std::io::Cursor::new(bytes);
    let mut archive = ZipArchive::new(cursor).map_err(|err| {
        SyncError::Archive(format!("failed to open curated plugins zip archive: {err}"))
    })?;

    if archive.len() > CURATED_PLUGINS_MAX_ARCHIVE_ENTRIES {
        return Err(SyncError::Archive(format!(
            "curated plugins archive exceeds {CURATED_PLUGINS_MAX_ARCHIVE_ENTRIES} entries"
        )));
    }
    let mut extracted_bytes = 0;
    let mut buffer = [0; 64 * 1024];
    for index in 0..archive.len() {
        deadline.remaining("extracting the curated plugins archive")?;
        let mut entry = archive.by_index(index).map_err(|err| {
            SyncError::Archive(format!("failed to read curated plugins zip entry: {err}"))
        })?;
        let Some(relative_path) = entry.enclosed_name() else {
            return Err(SyncError::Archive(format!(
                "curated plugins zip entry `{}` escapes extraction root",
                entry
                    .name()
                    .unwrap_or_else(|_| String::from_utf8_lossy(entry.name_raw()))
            )));
        };

        let mut components = relative_path.components();
        let Some(std::path::Component::Normal(_)) = components.next() else {
            continue;
        };

        let output_relative = components.fold(PathBuf::new(), |mut path, component| {
            if let std::path::Component::Normal(segment) = component {
                path.push(segment);
            }
            path
        });
        if output_relative.as_os_str().is_empty() {
            continue;
        }

        let output_path = destination.join(&output_relative);
        // A mid-path `C:name` segment passes `enclosed_name` as an ordinary
        // segment but is a drive prefix once pushed, replacing `destination`.
        if !output_path.starts_with(destination) {
            return Err(SyncError::Archive(format!(
                "curated plugins zip entry `{}` escapes extraction root",
                relative_path.display()
            )));
        }
        if entry.is_dir() {
            std::fs::create_dir_all(&output_path).map_err(|err| {
                archive_output_path_error(&output_path, /*directory*/ true, err)
            })?;
            continue;
        }

        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                archive_output_path_error(parent, /*directory*/ true, err)
            })?;
        }
        let mut output = std::fs::File::create(&output_path).map_err(|err| {
            archive_output_path_error(&output_path, /*directory*/ false, err)
        })?;
        loop {
            deadline.remaining("extracting the curated plugins archive")?;
            let remaining = CURATED_PLUGINS_MAX_EXTRACTED_BYTES - extracted_bytes;
            let limit = (remaining + 1).min(buffer.len() as u64) as usize;
            let copied = match entry.read(&mut buffer[..limit]) {
                Ok(0) => break,
                Ok(copied) => copied,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    return Err(SyncError::Archive(format!(
                        "failed to read curated plugins zip entry for {}: {err}",
                        output_path.display()
                    )));
                }
            };
            if copied as u64 > remaining {
                return Err(SyncError::Archive(format!(
                    "curated plugins archive exceeds {CURATED_PLUGINS_MAX_EXTRACTED_BYTES} extracted bytes"
                )));
            }
            deadline.remaining("writing the curated plugins archive")?;
            output.write_all(&buffer[..copied]).map_err(|err| {
                SyncError::Local(format!(
                    "failed to write curated plugins file {}: {err}",
                    output_path.display()
                ))
            })?;
            extracted_bytes += copied as u64;
        }
        apply_zip_permissions(&entry, &output_path).map_err(SyncError::Local)?;
    }

    Ok(())
}

fn archive_output_path_error(path: &Path, directory: bool, err: io::Error) -> SyncError {
    let entry_type = if directory { "directory" } else { "file" };
    let detail = format!("failed to create curated plugins {entry_type} {}: {err}", path.display());
    // A file/directory collision inside the otherwise empty staging tree can
    // be specific to this archive. Disk and permission errors cannot be fixed
    // by downloading another package to the same destination.
    if matches!(
        err.kind(),
        io::ErrorKind::AlreadyExists | io::ErrorKind::IsADirectory | io::ErrorKind::NotADirectory
    ) || (err.kind() == io::ErrorKind::PermissionDenied
        // Windows can report access denied when File::create targets a directory.
        && path.symlink_metadata().is_ok_and(|metadata| metadata.is_dir() != directory))
    {
        SyncError::Archive(detail)
    } else {
        SyncError::Local(detail)
    }
}

fn apply_zip_permissions(
    _entry: &zip::read::ZipFile<'_, std::io::Cursor<&[u8]>>,
    _output_path: &Path,
) -> Result<(), String> {
    #[cfg(unix)]
    if let Some(mode) = _entry.unix_mode() {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(_output_path, std::fs::Permissions::from_mode(mode & 0o777))
            .map_err(|err| format!("failed to restore archive file permissions: {err}"))?;
    }
    Ok(())
}
