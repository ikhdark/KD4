//! Integration between JSONL rollouts and the SQLite state runtime.
//!
//! `codex-state` owns the SQLite schema and runtime. This module owns the
//! rollout-specific initialization, backfill, and reconciliation
//! behavior that cannot live in `codex-state` without introducing a crate
//! dependency cycle.

use crate::config::RolloutConfig;
use crate::config::RolloutConfigView;
use crate::metadata;
use crate::sqlite_metrics;
use anyhow::Context;
pub use codex_state::LogEntry;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::warn;

mod backfill_schedule;
mod move_recovery;
mod recovery;
mod row_repair;
mod thread_queries;

pub use recovery::flag_abandoned_rollout_publications;
pub use recovery::flag_abandoned_rollout_publications_of;
pub use recovery::settle_abandoned_rollout_publication;
pub use row_repair::apply_archive_hint;
pub use row_repair::extract_rollout_metadata;
pub use row_repair::normalize_cwd_for_state_db;
pub use row_repair::read_repair_rollout_path;
pub use row_repair::reconcile_rollout;
pub use thread_queries::find_rollout_path_by_id;
pub use thread_queries::list_search_threads_db;
pub use thread_queries::list_threads_db;
use backfill_schedule::BACKFILL_REFRESH_INTERVAL;
use backfill_schedule::BACKFILL_RESUME_DELAY;
use backfill_schedule::spawn_backfill_refresh;

pub(crate) const BACKFILL_STATE_UNREADABLE: &str = "failed to read backfill state at";

const LOG_TARGET: &str = module_path!();

/// Core-facing handle to the SQLite-backed state runtime.
pub type StateDbHandle = Arc<codex_state::StateRuntime>;

/// Initialize the state runtime for thread state persistence.
///
/// This is the process entry point for local state: it opens the SQLite-backed
/// runtime, starts the rollout metadata owner, and returns the initialized handle.
pub async fn init(config: &impl RolloutConfigView) -> Option<StateDbHandle> {
    let config = RolloutConfig::from_view(config);
    match try_init_with_roots(config.codex_home, config.sqlite_home).await {
        Ok(runtime) => Some(runtime),
        Err(err) => {
            emit_startup_warning(&format!("failed to initialize state runtime: {err:#}"));
            None
        }
    }
}

/// Initialize the state runtime and return any initialization error to the caller.
///
/// Prefer [`init`] unless the caller needs to surface the exact failure after
/// tracing or UI setup has completed.
pub async fn try_init(config: &impl RolloutConfigView) -> anyhow::Result<StateDbHandle> {
    let config = RolloutConfig::from_view(config);
    try_init_with_roots(config.codex_home, config.sqlite_home).await
}

/// Replace one damaged runtime database, unless it belongs to another rollout home.
pub async fn recover_for_fresh_start(
    config: &impl RolloutConfigView,
    database_path: PathBuf,
) -> anyhow::Result<Vec<codex_state::RuntimeDbBackup>> {
    let root = canonical_rollout_root(&RolloutConfig::from_view(config).codex_home).await?;
    codex_state::StateRuntime::recover_for_fresh_start(database_path, &root).await
}

async fn canonical_rollout_root(codex_home: &Path) -> anyhow::Result<PathBuf> {
    async {
        tokio::fs::create_dir_all(codex_home).await?;
        tokio::fs::canonicalize(codex_home).await
    }
    .await
    .with_context(|| format!("failed to resolve the rollout home {}", codex_home.display()))
}

/// Startup opens the schema and starts the existing background coverage owner.
/// Catalog readers wait for certification before relying on the index.
async fn try_init_with_roots(
    codex_home: PathBuf,
    sqlite_home: PathBuf,
) -> anyhow::Result<StateDbHandle> {
    let root = canonical_rollout_root(&codex_home).await?;
    let runtime = codex_state::StateRuntime::init(sqlite_home.clone(), &root)
        .await
        .with_context(|| {
            format!(
                "failed to initialize state runtime at {}",
                sqlite_home.display()
            )
        })?;
    // A crashed owner's witness must withdraw coverage before the first reader.
    // An inspection that failed established nothing, so it cannot leave the
    // previous certificate in force for this runtime's readers.
    if let Err(error) = flag_abandoned_rollout_publications(&runtime, &codex_home).await {
        runtime.close().await;
        return Err(error).context("failed to inspect unsettled rollout publications");
    }
    let backfill_state = match runtime.get_backfill_state().await {
        Ok(state) => state,
        Err(err) => {
            runtime.close().await;
            anyhow::bail!(
                "{BACKFILL_STATE_UNREADABLE} {}: {err}",
                codex_home.display()
            );
        }
    };
    let initial_delay = if backfill_state.coverage_certified() {
        BACKFILL_REFRESH_INTERVAL
    } else {
        BACKFILL_RESUME_DELAY
    };
    spawn_backfill_refresh(
        &runtime,
        codex_home,
        metadata::BackfillMemo::default(),
        initial_delay,
    );
    Ok(runtime)
}

fn emit_startup_warning(message: &str) {
    warn!("{message}");
    if !tracing::dispatcher::has_been_set() {
        #[allow(clippy::print_stderr)]
        {
            eprintln!("{message}");
        }
    }
}

/// Build a SQLite telemetry recorder backed by an OTEL metrics client.
pub fn sqlite_telemetry_recorder(
    metrics: codex_otel::MetricsClient,
    originator: &str,
) -> codex_state::DbTelemetryHandle {
    sqlite_metrics::recorder(metrics, originator)
}
