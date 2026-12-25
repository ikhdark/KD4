//! Which transport a curated refresh tries, in which order, within its time budget.

use std::cell::Cell;
use std::fs::File;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_http_client::RouteAwareClientPool;
use tempfile::TempDir;
use tracing::warn;

use codex_login::default_client::create_client_pool_without_request_logging;

mod archive;
mod attempt_metrics;
mod checkout;
mod git;
mod staging;

use archive::sync_openai_plugins_repo_via_backup_archive;
use archive::sync_openai_plugins_repo_via_http;
use git::sync_openai_plugins_repo_via_git;
pub use checkout::curated_plugins_api_marketplace_path;
pub use checkout::curated_plugins_repo_path;
pub use checkout::read_curated_plugins_sha;
pub(crate) use checkout::CURATED_SHA_UNAVAILABLE;
pub(crate) use checkout::curated_plugins_marketplace_path;
pub(crate) use checkout::lock_curated_plugins_catalog;
pub(crate) use checkout::lock_curated_plugins_startup_sync;
use attempt_metrics::SyncAttempt;
use attempt_metrics::SyncTransport;
use checkout::CURATED_PLUGINS_LOCK_POLL_INTERVAL;
use checkout::CURATED_PLUGINS_PUBLICATION_LOCK_FILE;
use checkout::CURATED_TREE_REVISION;
use checkout::activate_curated_repo;
use checkout::committed_revision;
use checkout::curated_plugins_sha_path;
use checkout::ensure_marketplace_manifest_exists;
use checkout::lock_publication_until;
use checkout::lock_snapshot_until;
use checkout::marketplace_manifest_present;
use checkout::open_curated_lock;
use checkout::publish_curated_plugins_sha;
use checkout::recover_and_read_committed_revision;
use checkout::stage_curated_plugins_sha;
use checkout::try_lock;
use staging::prepare_curated_repo_parent_and_temp_dir;
use staging::remove_stale_curated_repo_temp_dirs;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const GITHUB_API_BASE_URL: &str = "https://api.github.com";
const CURATED_PLUGINS_BACKUP_ARCHIVE_API_URL: &str =
    "https://chatgpt.com/backend-api/plugins/export/curated";
const CURATED_PLUGINS_REFRESH_LOCK_FILE: &str = ".tmp/plugins.refresh.lock";
const CURATED_PLUGINS_REFRESH_BUDGET: Duration = Duration::from_secs(60);
const CURATED_PLUGINS_BOOTSTRAP_BUDGET: Duration = Duration::from_secs(120);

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
    let git = SyncAttempt::record(
        SyncTransport::Git,
        sync_openai_plugins_repo_via_git(refresh, Path::new("git")),
    );
    let git_err = match &git.result {
        Err(err) if err.can_fallback(refresh.deadline) => err,
        _ => return git.finish(),
    };
    warn!(
        error = %git_err,
        "git sync failed for curated plugin sync; falling back to GitHub HTTP"
    );

    let http = SyncAttempt::record(
        SyncTransport::Http,
        sync_openai_plugins_repo_via_http(refresh, GITHUB_API_BASE_URL, http_clients),
    );
    let http_err = match &http.result {
        Err(err) if err.can_fallback(refresh.deadline) => err,
        _ => return http.finish(),
    };
    if refresh.starting_sha.is_some() {
        http.record_final();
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
            http.record_final();
            return Ok(revision);
        }
        Err(err) => {
            http.record_final();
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
    SyncAttempt::record(SyncTransport::ExportArchive, result).finish().map_err(|export_err| {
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
