//! Integration between JSONL rollouts and the SQLite state runtime.
//!
//! `codex-state` owns the SQLite schema and runtime. This module owns the
//! rollout-specific initialization, backfill, and reconciliation
//! behavior that cannot live in `codex-state` without introducing a crate
//! dependency cycle.

use crate::config::RolloutConfig;
use crate::config::RolloutConfigView;
use crate::list::Cursor;
use crate::list::SortDirection;
use crate::list::ThreadSortKey;
use crate::metadata;
use crate::sqlite_metrics;
use anyhow::Context;
use chrono::Utc;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionSource;
pub use codex_state::LogEntry;
use codex_utils_absolute_path::normalize_for_path_comparison;
use serde_json::Value;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

/// Core-facing handle to the SQLite-backed state runtime.
pub type StateDbHandle = Arc<codex_state::StateRuntime>;

/// Reconciliation cadence once coverage is settled.
const BACKFILL_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
/// Pause before a process's first pass, so it never competes with the first model
/// request, and before resuming a pass that had more work left. Also the first
/// retry after an unresolved pass while coverage is uncertified.
const BACKFILL_RESUME_DELAY: Duration = Duration::from_secs(1);
/// One pass, after which it hands the claim back and resumes from its checkpoint.
const BACKFILL_PASS_BOUND: Duration = Duration::from_secs(20);
const _: () = assert!(
    metadata::BACKFILL_LEASE_SECONDS as u64 > BACKFILL_PASS_BOUND.as_secs(),
    "a backfill lease must outlive the bound that limits each pass"
);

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

/// Startup opens the schema and starts the existing background coverage owner.
/// Catalog readers wait for certification before relying on the index.
async fn try_init_with_roots(
    codex_home: PathBuf,
    sqlite_home: PathBuf,
) -> anyhow::Result<StateDbHandle> {
    let runtime = codex_state::StateRuntime::init(sqlite_home.clone())
        .await
        .with_context(|| {
            format!(
                "failed to initialize state runtime at {}",
                sqlite_home.display()
            )
        })?;
    let binding = async {
        tokio::fs::create_dir_all(&codex_home).await?;
        let root = tokio::fs::canonicalize(&codex_home).await?;
        let supported_roots = [
            codex_home.join(crate::SESSIONS_SUBDIR),
            codex_home.join(crate::ARCHIVED_SESSIONS_SUBDIR),
            root.join(crate::SESSIONS_SUBDIR),
            root.join(crate::ARCHIVED_SESSIONS_SUBDIR),
        ];
        runtime.bind_thread_index_rollout_root(&root, &supported_roots).await
    }.await;
    if let Err(error) = binding {
        runtime.close().await;
        return Err(error).context("failed to bind the SQLite thread index to its rollout home");
    }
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
                "failed to read backfill state at {}: {err}",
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

fn spawn_backfill_refresh(
    runtime: &StateDbHandle,
    codex_home: PathBuf,
    mut backfill_memo: metadata::BackfillMemo,
    initial_delay: Duration,
) {
    let weak = std::sync::Arc::downgrade(runtime);
    let mut coverage_changes = runtime.thread_index_coverage_changes();
    tokio::spawn(async move {
        let mut delay = initial_delay;
        let mut uncertified_retry = BACKFILL_RESUME_DELAY;
        loop {
            let next_pass = tokio::time::Instant::now() + delay;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep_until(next_pass) => break,
                    update = coverage_changes.changed() => {
                        if update.is_err() {
                            return;
                        }
                        let Some(runtime) = weak.upgrade() else {
                            return;
                        };
                        if !runtime.thread_index_certified().await {
                            break;
                        }
                    }
                }
            }
            let Some(runtime) = weak.upgrade() else {
                break;
            };
            let refresh = refresh_backfill_once(&runtime, &codex_home, &mut backfill_memo).await;
            coverage_changes.borrow_and_update();
            let Ok(remainder) = refresh else {
                // A failed refresh never entered the traversal. Keep its memo and
                // checkpoint, but don't schedule from the previous pass's result.
                delay = uncertified_retry;
                uncertified_retry = uncertified_retry
                    .saturating_mul(2)
                    .min(BACKFILL_REFRESH_INTERVAL);
                continue;
            };
            // Archive and delete wait on certification (`await_thread_index`), and a
            // rollout that a live writer changed mid-extraction leaves the pass
            // unresolved. Retry an uncertified index soon, backing off to the refresh
            // interval so a persistent gap keeps the normal cadence. A pass with an
            // unresolved failure still never certifies coverage.
            let retry_uncertified = !matches!(
                remainder,
                Some(metadata::PassRemainder::DiscoveryPending | metadata::PassRemainder::Stopped)
            ) && !runtime.thread_index_certified().await;
            if retry_uncertified {
                delay = uncertified_retry;
                uncertified_retry = uncertified_retry
                    .saturating_mul(2)
                    .min(BACKFILL_REFRESH_INTERVAL);
                continue;
            }
            uncertified_retry = BACKFILL_RESUME_DELAY;
            delay = match remainder {
                // A fairness slice is not a failed traversal; it released its lease already.
                Some(metadata::PassRemainder::DiscoveryPending) => Duration::ZERO,
                Some(metadata::PassRemainder::Stopped) => BACKFILL_RESUME_DELAY,
                Some(metadata::PassRemainder::Settled | metadata::PassRemainder::Unresolved) => {
                    BACKFILL_REFRESH_INTERVAL
                }
                // No claim: another worker holds it, or a killed one's lease is running out.
                None if matches!(
                    runtime.get_backfill_state().await,
                    Ok(state) if state.status == codex_state::BackfillStatus::Running
                ) =>
                {
                    BACKFILL_RESUME_DELAY
                }
                None => BACKFILL_REFRESH_INTERVAL,
            };
        }
    });
}

/// Only this maintenance owner resolves abandoned moves. The stable logical
/// lease excludes a live mover, and checking both exact endpoints avoids a
/// request-time inventory walk or a guessed winner after an ambiguous failure.
async fn recover_pending_indexed_rollout_moves(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
) -> anyhow::Result<()> {
    for id in runtime.pending_indexed_rollout_move_ids().await? {
        if runtime.backfill_stop_requested() {
            break;
        }
        let result = async {
            let _lease = match crate::acquire_thread_writer(codex_home, id).await {
                Ok(lease) => lease,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            let Some((source, destination, archive)) = runtime.pending_indexed_rollout_move(id).await?
            else {
                return Ok(());
            };
            let source = crate::try_existing_rollout_path(&source).await?;
            let destination = crate::try_existing_rollout_path(&destination).await?;
            let (path, archived) = match (source, destination) {
                (Some(path), None) => (path, !archive),
                (None, Some(path)) => (path, archive),
                _ => anyhow::bail!("cannot establish one physical rollout after a pending move"),
            };
            anyhow::ensure!(crate::verified_rollout_thread_id(&path).await? == id,
                "pending rollout move path belongs to a different thread");
            let existing = runtime.get_thread(id).await?;
            let indexed = existing.as_ref().is_some_and(|row| {
                crate::plain_rollout_path(&row.rollout_path) == crate::plain_rollout_path(&path)
                    && row.archived_at.is_some() == archived
            });
            if !indexed {
                anyhow::ensure!(reconcile_rollout(runtime, &path, Some(archived)).await,
                    "failed to reconcile the committed rollout move");
            }
            runtime.finish_indexed_rollout_move(id).await
        }.await;
        if let Err(error) = result {
            warn!(%id, %error, "pending rollout move still blocks thread index coverage");
        }
    }
    Ok(())
}

/// A live writer commits a publication witness before it publishes rollout
/// bytes its row does not cover, and removes it once its metadata settled. A
/// free writer lease proves that no owner is left to settle a witness, so the
/// certificate is withdrawn until [`recover_pending_rollout_publications`]
/// reconciles that rollout. A held lease is a live owner, whose bounded lag is
/// the ordinary settlement delay, not a crash. Marking only an exact epoch keeps
/// a witness that a newer owner opened after the probe. A lease that could not
/// be probed proves no live owner either, so it withholds coverage the same way
/// until recovery under that lease, or a still-live owner, settles the epoch.
pub async fn flag_abandoned_rollout_publications(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
) -> anyhow::Result<()> {
    // One probe per thread, as in recovery: two handles of this process probing
    // one lease at once would each read the other as a live owner.
    let mut slots = std::collections::HashMap::new();
    let mut threads: Vec<(ThreadId, Vec<i64>)> = Vec::new();
    for (id, generation, abandoned) in runtime.rollout_publication_witnesses().await? {
        if abandoned {
            continue;
        }
        let slot = *slots.entry(id).or_insert_with(|| {
            threads.push((id, Vec::new()));
            threads.len() - 1
        });
        threads[slot].1.push(generation);
    }
    for batch in threads.chunks(PUBLICATION_LEASE_PROBE_CONCURRENCY) {
        let ownerless = futures::future::join_all(
            batch
                .iter()
                .map(|(id, _)| rollout_publication_owner_is_gone(codex_home, *id)),
        )
        .await;
        // Only the epochs read before the probe, in witness order.
        for ((id, generations), ownerless) in batch.iter().zip(ownerless) {
            if !ownerless {
                continue;
            }
            for generation in generations {
                runtime.mark_rollout_publication_abandoned(*id, *generation).await?;
            }
        }
    }
    Ok(())
}

/// Thread leases probed at once by [`flag_abandoned_rollout_publications`].
const PUBLICATION_LEASE_PROBE_CONCURRENCY: usize = 8;

/// Whether no live owner is left to settle this thread's publication witnesses.
async fn rollout_publication_owner_is_gone(codex_home: &Path, id: ThreadId) -> bool {
    match crate::acquire_thread_writer(codex_home, id).await {
        // Release at once: this probe must not delay a real owner's acquisition.
        Ok(free) => {
            drop(free);
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
        Err(error) => {
            warn!(%id, %error, "could not probe the writer lease of an unsettled rollout publication; withholding thread index coverage");
            true
        }
    }
}

/// [`flag_abandoned_rollout_publications`] for one thread, for a reader that
/// relies on that thread's row alone. It marks only the epochs read before the
/// probe, and says nothing about any other thread.
pub async fn flag_abandoned_rollout_publications_of(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
    id: ThreadId,
) -> anyhow::Result<()> {
    let witnesses = runtime.rollout_publications(id).await?;
    if witnesses.is_empty() || !rollout_publication_owner_is_gone(codex_home, id).await {
        return Ok(());
    }
    for (_, generation) in witnesses {
        runtime.mark_rollout_publication_abandoned(id, generation).await?;
    }
    Ok(())
}

/// Reconcile the canonical rollout of an ownerless publication witness, then
/// remove exactly the epoch that was reconciled. The caller must own the stable
/// writer lease for `id`: the maintenance owner after it acquired a free lease,
/// or an opener that must not wait on the certificate this witness withholds.
pub async fn settle_abandoned_rollout_publication(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
    id: ThreadId,
) -> anyhow::Result<()> {
    // Only the epochs read here are settled; the caller's lease means nobody can
    // open a newer one meanwhile, and a later one would keep its own witness.
    let witnesses = runtime.rollout_publications(id).await?;
    let Some((recorded, _)) = witnesses.last() else {
        return Ok(());
    };
    // Archival may have moved the file after the witness named its active path.
    let plain = crate::plain_rollout_path(recorded);
    let active = crate::try_existing_rollout_path(&plain).await?;
    let archived = match plain.file_name() {
        Some(name) => {
            crate::try_existing_rollout_path(
                &codex_home.join(crate::ARCHIVED_SESSIONS_SUBDIR).join(name),
            )
            .await?
        }
        None => None,
    };
    let (path, archived) = match (active, archived) {
        (Some(path), None) => (Some(path), false),
        (None, Some(path)) => (Some(path), true),
        // The witness preceded every byte, so a crash can leave no rollout at all.
        (None, None) => (None, false),
        // A writer resumed in the archive recorded the archived path itself, so
        // both probes can name one file. Only two distinct files are ambiguous.
        (Some(active), Some(archived)) => {
            anyhow::ensure!(
                tokio::fs::canonicalize(&active).await? == tokio::fs::canonicalize(&archived).await?,
                "cannot establish one physical rollout for an unsettled publication"
            );
            (Some(archived), true)
        }
    };
    if let Some(path) = path {
        anyhow::ensure!(
            crate::verified_rollout_thread_id(&path).await? == id,
            "unsettled rollout publication path belongs to a different thread"
        );
        anyhow::ensure!(
            reconcile_rollout(runtime, &path, Some(archived)).await,
            "failed to reconcile the published rollout"
        );
    }
    for (_, generation) in witnesses {
        runtime.finish_rollout_publication(id, generation).await?;
    }
    Ok(())
}

/// Only this maintenance owner settles witnesses of writers that are gone; the
/// stable lease excludes a live owner exactly as it does for abandoned moves.
async fn recover_pending_rollout_publications(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
) -> anyhow::Result<()> {
    let mut settled = std::collections::HashSet::new();
    for (id, _, _) in runtime.rollout_publication_witnesses().await? {
        if runtime.backfill_stop_requested() {
            break;
        }
        // One lease and reconciliation covers every epoch of the thread.
        if !settled.insert(id) {
            continue;
        }
        let result = async {
            let _lease = match crate::acquire_thread_writer(codex_home, id).await {
                Ok(lease) => lease,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            settle_abandoned_rollout_publication(runtime, codex_home, id).await
        }
        .await;
        if let Err(error) = result {
            warn!(%id, %error, "unsettled rollout publication still blocks thread index coverage");
        }
    }
    Ok(())
}

/// One periodic reconciliation pass: reopen coverage completed at least one
/// interval ago, then reconcile within a bound. `memo` holds this runtime's
/// earlier outcomes, so only rollouts whose inputs changed are read again.
/// Failure to start is distinct from an unclaimed pass or discovery continuation.
async fn refresh_backfill_once(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
    memo: &mut metadata::BackfillMemo,
) -> anyhow::Result<Option<metadata::PassRemainder>> {
    recover_pending_indexed_rollout_moves(runtime, codex_home).await?;
    recover_pending_rollout_publications(runtime, codex_home).await?;
    if let Err(error) = runtime.request_backfill_refresh(60).await {
        warn!(%error, "rollout metadata reconciliation remains pending");
        return Err(error);
    }
    let stop_at = tokio::time::Instant::now() + BACKFILL_PASS_BOUND;
    metadata::backfill_sessions_until(
        runtime,
        codex_home,
        metadata::BACKFILL_LEASE_SECONDS,
        memo,
        stop_at,
    )
    .await;
    Ok(memo.last_pass_remainder())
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

/// Open the DB if it exists and its startup backfill has already completed.
///
/// Unlike [`init`], this helper does not run rollout backfill. It is for
/// optional local reads from non-owning contexts such as remote app-server mode.
pub async fn get_state_db(config: &impl RolloutConfigView) -> Option<StateDbHandle> {
    let state_path = codex_state::state_db_path(config.sqlite_home());
    if !tokio::fs::try_exists(&state_path).await.unwrap_or(false) {
        codex_state::record_fallback(
            "get_state_db",
            "db_unavailable",
            /*telemetry_override*/ None,
        );
        return None;
    }
    let runtime = match codex_state::StateRuntime::init_for_read(config.sqlite_home().to_path_buf()).await
    {
        Ok(runtime) => runtime,
        Err(_) => {
            codex_state::record_fallback(
                "get_state_db",
                "db_error",
                /*telemetry_override*/ None,
            );
            return None;
        }
    };
    let root = match tokio::fs::canonicalize(config.codex_home()).await {
        Ok(root) => root,
        Err(error) => {
            warn!(%error, "failed to resolve rollout home for the SQLite thread index");
            return None;
        }
    };
    if let Err(error) = runtime.verify_thread_index_rollout_root(&root).await {
        warn!(%error, "SQLite thread index belongs to a different or unbound rollout home");
        return None;
    }
    require_backfill_complete(runtime, config.codex_home()).await
}

/// Build a SQLite telemetry recorder backed by an OTEL metrics client.
pub fn sqlite_telemetry_recorder(
    metrics: codex_otel::MetricsClient,
    originator: &str,
) -> codex_state::DbTelemetryHandle {
    sqlite_metrics::recorder(metrics, originator)
}

/// Periodic refresh keeps a valid certificate while reconciling newer rows, but
/// a known session-metadata gap revokes it: missing lineage is not absence.
async fn require_backfill_complete(
    runtime: StateDbHandle,
    codex_home: &Path,
) -> Option<StateDbHandle> {
    match runtime.get_backfill_state().await {
        Ok(state) if state.coverage_certified() => Some(runtime),
        Ok(state) => {
            warn!(
                "state db backfill not complete at {} (status: {})",
                codex_home.display(),
                state.status.as_str()
            );
            codex_state::record_fallback(
                "get_state_db",
                "backfill_incomplete",
                /*telemetry_override*/ None,
            );
            None
        }
        Err(err) => {
            warn!(
                "failed to read backfill state at {}: {err}",
                codex_home.display()
            );
            codex_state::record_fallback(
                "get_state_db",
                "db_error",
                /*telemetry_override*/ None,
            );
            None
        }
    }
}

fn cursor_to_anchor(cursor: Option<&Cursor>) -> Option<codex_state::Anchor> {
    let cursor = cursor?;
    let millis = cursor.timestamp().unix_timestamp_nanos() / 1_000_000;
    let millis = i64::try_from(millis).ok()?;
    let ts = chrono::DateTime::<Utc>::from_timestamp_millis(millis)?;
    Some(codex_state::Anchor {
        ts,
        id: cursor.thread_id(),
    })
}

pub fn normalize_cwd_for_state_db(cwd: &Path) -> PathBuf {
    normalize_for_path_comparison(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

/// List thread metadata from SQLite without rollout directory traversal.
#[allow(clippy::too_many_arguments)]
pub async fn list_threads_db(
    context: &codex_state::StateRuntime,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    sort_direction: SortDirection,
    allowed_sources: &[SessionSource],
    cwd_filters: Option<&[PathBuf]>,
    relation_filter: Option<codex_state::ThreadRelationFilter>,
    archived: bool,
    project_id: Option<Option<&str>>,
    search_term: Option<&str>,
) -> anyhow::Result<codex_state::ThreadsPage> {
    list_threads_db_matching(
        context, page_size, cursor, sort_key, sort_direction, allowed_sources,
        cwd_filters, relation_filter, archived, project_id, search_term, None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn list_search_threads_db(
    context: &codex_state::StateRuntime,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    sort_direction: SortDirection,
    allowed_sources: &[SessionSource],
    archived: bool,
    candidate_ids: &[ThreadId],
) -> anyhow::Result<codex_state::ThreadsPage> {
    list_threads_db_matching(
        context, page_size, cursor, sort_key, sort_direction, allowed_sources,
        None, None, archived, None, None, Some(candidate_ids),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn list_threads_db_matching(
    context: &codex_state::StateRuntime,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    sort_direction: SortDirection,
    allowed_sources: &[SessionSource],
    cwd_filters: Option<&[PathBuf]>,
    relation_filter: Option<codex_state::ThreadRelationFilter>,
    archived: bool,
    project_id: Option<Option<&str>>,
    search_term: Option<&str>,
    candidate_ids: Option<&[ThreadId]>,
) -> anyhow::Result<codex_state::ThreadsPage> {
    let anchor = cursor_to_anchor(cursor);
    let allowed_sources: Vec<String> = allowed_sources
        .iter()
        .map(|value| match serde_json::to_value(value) {
            Ok(Value::String(s)) => s,
            Ok(other) => other.to_string(),
            Err(_) => String::new(),
        })
        .collect();
    let normalized_cwd_filters = cwd_filters.map(|filters| {
        filters
            .iter()
            .map(|cwd| normalize_cwd_for_state_db(cwd))
            .collect::<Vec<_>>()
    });
    let filters = codex_state::ThreadFilterOptions {
        project_id,
        archived_only: archived,
        allowed_sources: allowed_sources.as_slice(),
        cwd_filters: normalized_cwd_filters.as_deref(),
        anchor: anchor.as_ref(),
        sort_key,
        sort_direction,
        search_term,
    };
    context
        .list_threads(page_size, filters, relation_filter, candidate_ids)
        .await
}

/// Look up the rollout path for a thread id using SQLite.
pub async fn find_rollout_path_by_id(
    context: Option<&codex_state::StateRuntime>,
    thread_id: ThreadId,
    archived_only: Option<bool>,
    stage: &str,
) -> Option<PathBuf> {
    let ctx = context?;
    ctx.find_rollout_path_by_id(thread_id, archived_only)
        .await
        .unwrap_or_else(|err| {
            warn!("state db find_rollout_path_by_id failed during {stage}: {err}");
            None
        })
}

/// Extract a complete canonical metadata baseline without installing a SQLite row.
pub async fn extract_rollout_metadata(path: &Path) -> anyhow::Result<codex_state::ThreadMetadata> {
    let outcome = metadata::extract_metadata_from_rollout(path).await?;
    Ok(outcome.metadata)
}

/// Rebuild an index row from the committed rollout under the existing source fence.
pub async fn reconcile_rollout(
    ctx: &codex_state::StateRuntime,
    rollout_path: &Path,
    archived_only: Option<bool>,
) -> bool {
    let (Ok(expected), Ok(source_version)) = (
        metadata::expected_thread_metadata_for_rollout(ctx, rollout_path).await,
        metadata::rollout_source_version(rollout_path).await,
    ) else {
        return false;
    };
    let outcome = match metadata::extract_metadata_from_rollout(rollout_path).await {
        Ok(outcome) => outcome,
        Err(err) => {
            warn!(
                "state db reconcile_rollout extraction failed {}: {err}",
                rollout_path.display()
            );
            return false;
        }
    };
    let parent_thread_id = outcome.parent_thread_id;
    let mut metadata = outcome.metadata;
    metadata.cwd = normalize_cwd_for_state_db(&metadata.cwd);
    if let Ok(Some(existing_metadata)) = ctx.get_thread(metadata.id).await {
        metadata.prefer_existing_git_info(&existing_metadata);
        metadata.prefer_existing_explicit_title(&existing_metadata);
    }
    match archived_only {
        Some(true) if metadata.archived_at.is_none() => {
            metadata.archived_at = Some(metadata.updated_at);
        }
        Some(false) => {
            metadata.archived_at = None;
        }
        Some(true) | None => {}
    }
    let reconciled = match metadata::prepare_request_source_fence(source_version).await {
        Ok(source_fence) => ctx
            .reconcile_thread_metadata(&metadata, expected.as_ref(), source_fence)
            .await,
        Err(error) => Err(error),
    };
    if let Err(err) = reconciled {
        warn!(
            "state db reconcile_rollout upsert failed {}: {err}",
            rollout_path.display()
        );
        return false;
    }
    if let Err(error) = ctx
        .patch_existing_thread_metadata(metadata.id, |current| {
            let Some(physical_path) = crate::compression::existing_rollout_path_blocking(rollout_path) else {
                return;
            };
            current.rollout_path = physical_path;
            match archived_only {
                Some(true) if current.archived_at.is_none() => {
                    current.archived_at = Some(metadata.updated_at)
                }
                Some(false) => current.archived_at = None,
                _ => {}
            }
        })
        .await
    {
        warn!(%error, "rollout location reconciliation remains pending");
        return false;
    }
    if let Some(parent_thread_id) = parent_thread_id
        && let Err(err) = ctx
            .infer_thread_spawn_edge_if_absent(parent_thread_id, metadata.id)
            .await
    {
        warn!(
            "state db reconcile_rollout parent edge update failed {}: {err}",
            rollout_path.display()
        );
        return false;
    }
    true
}

/// Repair a thread's rollout path after filesystem fallback succeeds.
pub async fn read_repair_rollout_path(
    context: Option<&codex_state::StateRuntime>,
    thread_id: Option<ThreadId>,
    archived_only: Option<bool>,
    rollout_path: &Path,
) {
    let Some(ctx) = context else {
        return;
    };

    // Fast path: update an existing metadata row in place, but avoid writes when
    // read-repair computes no effective change.
    let mut saw_existing_metadata = false;
    if let Some(thread_id) = thread_id
        && let Ok(Some(metadata)) = ctx.get_thread(thread_id).await
    {
        saw_existing_metadata = true;
        let mut repaired = metadata.clone();
        repaired.rollout_path = crate::compression::existing_rollout_path(rollout_path)
            .await
            .unwrap_or_else(|| rollout_path.to_path_buf());
        repaired.cwd = normalize_cwd_for_state_db(&repaired.cwd);
        match archived_only {
            Some(true) if repaired.archived_at.is_none() => {
                repaired.archived_at = Some(repaired.updated_at);
            }
            Some(false) => {
                repaired.archived_at = None;
            }
            Some(true) | None => {}
        }
        if repaired == metadata {
            return;
        }
        warn!("state db discrepancy during read_repair_rollout_path: upsert_needed (fast path)");
        if let Err(err) = ctx
            .patch_existing_thread_metadata(thread_id, |current| {
                let Some(physical_path) = crate::compression::existing_rollout_path_blocking(rollout_path) else {
                    return;
                };
                current.rollout_path = physical_path;
                current.cwd = normalize_cwd_for_state_db(&current.cwd);
                match archived_only {
                    Some(true) if current.archived_at.is_none() => {
                        current.archived_at = Some(current.updated_at)
                    }
                    Some(false) => current.archived_at = None,
                    _ => {}
                }
            })
            .await
        {
            warn!(
                "state db read-repair upsert failed for {}: {err}",
                rollout_path.display()
            );
        } else {
            return;
        }
    }

    // Slow path: when the row is missing/unreadable (or direct upsert failed),
    // rebuild metadata from rollout contents and reconcile it into SQLite.
    if !saw_existing_metadata {
        warn!("state db discrepancy during read_repair_rollout_path: upsert_needed (slow path)");
    }
    reconcile_rollout(ctx, rollout_path, archived_only).await;
}
