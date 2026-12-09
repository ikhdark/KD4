//! Integration between JSONL rollouts and the SQLite state runtime.
//!
//! `codex-state` owns the SQLite schema and runtime. This module owns the
//! rollout-specific initialization, backfill, reconciliation, and fallback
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
use chrono::DateTime;
use chrono::Utc;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SessionSource;
pub use codex_state::LogEntry;
use codex_state::ThreadMetadataBuilder;
use codex_utils_absolute_path::normalize_for_path_comparison;
use futures::StreamExt;
use serde_json::Value;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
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
const MAX_CONCURRENT_ROLLOUT_PATH_VALIDATIONS: usize = 8;
/// Bound extra SQLite queries and relocation inventories when stale rows dominate.
const MAX_DB_LIST_REFILL_QUERIES: usize = 3;
/// Thread identities named in a page's stale-path record.
const STALE_PATH_SAMPLE_IDS: usize = 3;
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
    match try_init_with_roots(
        config.codex_home,
        config.sqlite_home,
        config.model_provider_id,
    )
    .await
    {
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
    try_init_with_roots(
        config.codex_home,
        config.sqlite_home,
        config.model_provider_id,
    )
    .await
}

/// Startup opens the schema and never waits for historical rollouts: serving is separate
/// from certification. Default listings and thread lookups are filesystem-backed, and readers
/// for which a missing row means absence wait for coverage themselves
/// ([`codex_state::StateRuntime::await_thread_index`]). The background owner builds the index.
async fn try_init_with_roots(
    codex_home: PathBuf,
    sqlite_home: PathBuf,
    default_model_provider_id: String,
) -> anyhow::Result<StateDbHandle> {
    let runtime =
        codex_state::StateRuntime::init(sqlite_home.clone(), default_model_provider_id.clone())
            .await
            .with_context(|| {
                format!(
                    "failed to initialize state runtime at {}",
                    sqlite_home.display()
                )
            })?;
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
        default_model_provider_id,
        metadata::BackfillMemo::default(),
        initial_delay,
    );
    Ok(runtime)
}

fn spawn_backfill_refresh(
    runtime: &StateDbHandle,
    codex_home: PathBuf,
    default_model_provider_id: String,
    mut backfill_memo: metadata::BackfillMemo,
    initial_delay: Duration,
) {
    let weak = std::sync::Arc::downgrade(runtime);
    tokio::spawn(async move {
        let mut delay = initial_delay;
        let mut uncertified_retry = BACKFILL_RESUME_DELAY;
        loop {
            tokio::time::sleep(delay).await;
            let Some(runtime) = weak.upgrade() else {
                break;
            };
            let refresh = refresh_backfill_once(
                &runtime,
                &codex_home,
                &default_model_provider_id,
                &mut backfill_memo,
            )
            .await;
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
            let retry_uncertified = remainder == Some(metadata::PassRemainder::Unresolved)
                && !runtime.thread_index_certified().await;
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

/// One periodic reconciliation pass: reopen coverage completed at least one
/// interval ago, then reconcile within a bound. `memo` holds this runtime's
/// earlier outcomes, so only rollouts whose inputs changed are read again.
/// Failure to start is distinct from an unclaimed pass or discovery continuation.
async fn refresh_backfill_once(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
    default_model_provider_id: &str,
    memo: &mut metadata::BackfillMemo,
) -> anyhow::Result<Option<metadata::PassRemainder>> {
    if let Err(error) = runtime.request_backfill_refresh(60).await {
        warn!(%error, "rollout metadata reconciliation remains pending");
        return Err(error);
    }
    let stop_at = tokio::time::Instant::now() + BACKFILL_PASS_BOUND;
    metadata::backfill_sessions_until(
        runtime,
        codex_home,
        default_model_provider_id,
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
    let runtime = match codex_state::StateRuntime::init_for_read(
        config.sqlite_home().to_path_buf(),
        config.model_provider_id().to_string(),
    )
    .await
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
    require_backfill_complete(runtime, config.sqlite_home()).await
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
/// Readers still fall back to rollout headers for fields not yet indexed.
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

/// List thread ids from SQLite for parity checks without rollout scanning.
#[allow(clippy::too_many_arguments)]
pub async fn list_thread_ids_db(
    context: Option<&codex_state::StateRuntime>,
    _codex_home: &Path,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    allowed_sources: &[SessionSource],
    model_providers: Option<&[String]>,
    archived_only: bool,
    stage: &str,
) -> Option<Vec<ThreadId>> {
    let ctx = context?;
    // StateRuntime's home is the SQLite root, which may differ from the rollout root.

    let anchor = cursor_to_anchor(cursor);
    let allowed_sources: Vec<String> = allowed_sources
        .iter()
        .map(|value| match serde_json::to_value(value) {
            Ok(Value::String(s)) => s,
            Ok(other) => other.to_string(),
            Err(_) => String::new(),
        })
        .collect();
    let model_providers = model_providers.map(<[String]>::to_vec);
    match ctx
        .list_thread_ids(
            page_size,
            anchor.as_ref(),
            sort_key,
            allowed_sources.as_slice(),
            model_providers.as_deref(),
            archived_only,
        )
        .await
    {
        Ok(ids) => Some(ids),
        Err(err) => {
            warn!("state db list_thread_ids failed during {stage}: {err}");
            None
        }
    }
}

/// List thread metadata from SQLite without rollout directory traversal.
#[allow(clippy::too_many_arguments)]
pub async fn list_threads_db(
    context: Option<&codex_state::StateRuntime>,
    codex_home: &Path,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    sort_direction: SortDirection,
    allowed_sources: &[SessionSource],
    model_providers: Option<&[String]>,
    cwd_filters: Option<&[PathBuf]>,
    relation_filter: Option<codex_state::ThreadRelationFilter>,
    archived: bool,
    project_id: Option<Option<&str>>,
    search_term: Option<&str>,
) -> Option<codex_state::ThreadsPage> {
    list_threads_db_matching(
        context, codex_home, page_size, cursor, sort_key, sort_direction, allowed_sources,
        model_providers, cwd_filters, relation_filter, archived, project_id, search_term, None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn list_search_threads_db(
    context: Option<&codex_state::StateRuntime>,
    codex_home: &Path,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    sort_direction: SortDirection,
    allowed_sources: &[SessionSource],
    archived: bool,
    candidate_ids: &[ThreadId],
) -> Option<codex_state::ThreadsPage> {
    list_threads_db_matching(
        context, codex_home, page_size, cursor, sort_key, sort_direction, allowed_sources,
        None, None, None, archived, None, None, Some(candidate_ids),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn list_threads_db_matching(
    context: Option<&codex_state::StateRuntime>,
    codex_home: &Path,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    sort_direction: SortDirection,
    allowed_sources: &[SessionSource],
    model_providers: Option<&[String]>,
    cwd_filters: Option<&[PathBuf]>,
    relation_filter: Option<codex_state::ThreadRelationFilter>,
    archived: bool,
    project_id: Option<Option<&str>>,
    search_term: Option<&str>,
    candidate_ids: Option<&[ThreadId]>,
) -> Option<codex_state::ThreadsPage> {
    let ctx = context?;
    // StateRuntime's home is the SQLite root, not the rollout root used for path repair.

    let anchor = cursor_to_anchor(cursor);
    let allowed_sources: Vec<String> = allowed_sources
        .iter()
        .map(|value| match serde_json::to_value(value) {
            Ok(Value::String(s)) => s,
            Ok(other) => other.to_string(),
            Err(_) => String::new(),
        })
        .collect();
    let model_providers = model_providers.map(<[String]>::to_vec);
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
        model_providers: model_providers.as_deref(),
        cwd_filters: normalized_cwd_filters.as_deref(),
        anchor: anchor.as_ref(),
        sort_key,
        sort_direction,
        search_term,
    };
    // Relationship-filtered listings intentionally treat persisted state as authoritative.
    if let Some(relation_filter) = relation_filter {
        return ctx.list_threads_by_relation(page_size, relation_filter, filters)
            .await
            .map_err(|err| warn!("state db list_threads failed: {err}"))
            .ok();
    }

    let mut result = codex_state::ThreadsPage {
        items: Vec::new(),
        parent_thread_ids: Default::default(),
        next_anchor: anchor.clone(),
        num_scanned_rows: 0,
    };
    let mut dropped_stale_paths = 0usize;
    let mut stale_sample = Vec::new();
    for _ in 0..=MAX_DB_LIST_REFILL_QUERIES {
        let filters = codex_state::ThreadFilterOptions {
            anchor: result.next_anchor.as_ref(),
            ..filters
        };
        let remaining = page_size - result.items.len();
        let page = match match candidate_ids {
            Some(ids) => ctx.list_threads_for_search(remaining, filters, ids).await,
            None => ctx.list_threads(remaining, filters).await,
        } {
            Ok(page) => page,
            Err(err) => {
                warn!("state db list_threads failed: {err}");
                return None;
            }
        };
        result.num_scanned_rows = result.num_scanned_rows.saturating_add(page.num_scanned_rows);
        result.next_anchor = page.next_anchor;
        let mut parent_thread_ids = page.parent_thread_ids;
        let mut validated = futures::stream::iter(page.items.into_iter().enumerate())
            .map(|(position, item)| async move {
                let existing_path =
                    crate::compression::existing_rollout_path(item.rollout_path.as_path()).await;
                let existing_path = match existing_path {
                    Some(path)
                        if crate::list::verified_rollout_thread_id(&path)
                            .await
                            .is_ok_and(|canonical_id| canonical_id != item.id) =>
                    {
                        None
                    }
                    // An unreadable file does not prove a different ID.
                    other => other,
                };
                (position, item, existing_path)
            })
            .buffer_unordered(MAX_CONCURRENT_ROLLOUT_PATH_VALIDATIONS)
            .collect::<Vec<_>>()
            .await;
        validated.sort_unstable_by_key(|(position, _, _)| *position);

        // One inventory of both roots serves all stale rows in this batch.
        let stale_ids = validated
            .iter()
            .filter(|(_, _, existing_path)| existing_path.is_none())
            .map(|(_, item, _)| item.id)
            .collect::<Vec<_>>();
        let relocations = crate::list::find_listed_rollout_relocations(codex_home, &stale_ids).await;
        for (_, mut item, existing_path) in validated {
            item.rollout_path = if let Some(existing_path) = existing_path {
                existing_path
            } else if let Some((path, is_archived)) = relocations.get(&item.id) {
                // Repair only a verified relocation, never delete on apparent absence.
                codex_state::record_fallback(
                    "find_thread_path",
                    "db_unavailable",
                    /*telemetry_override*/ None,
                );
                read_repair_rollout_path(Some(ctx), Some(item.id), Some(*is_archived), path).await;
                if *is_archived != archived {
                    continue;
                }
                path.clone()
            } else {
                if dropped_stale_paths < STALE_PATH_SAMPLE_IDS {
                    stale_sample.push(item.id.to_string());
                }
                dropped_stale_paths += 1;
                continue;
            };
            if let Some(parent_id) = parent_thread_ids.remove(&item.id) {
                result.parent_thread_ids.insert(item.id, parent_id);
            }
            result.items.push(item);
        }
        // Resume from the database's last inspected row, not the last surviving
        // row. This makes even an empty bounded page advance past stale rows.
        if result.items.len() == page_size || result.next_anchor.is_none() {
            break;
        }
    }
    if dropped_stale_paths > 0 {
        warn!(
            dropped_stale_paths,
            sample_thread_ids = %stale_sample.join(","),
            "state db discrepancy during list_threads_db: stale_db_path_dropped"
        );
    }
    Some(result)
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

/// Reconcile rollout items into SQLite, falling back to scanning the rollout file.
/// Extract a complete canonical metadata baseline without installing a SQLite row.
pub async fn extract_rollout_metadata(
    path: &Path,
    default_provider: &str,
) -> anyhow::Result<codex_state::ThreadMetadata> {
    let (outcome, _) = metadata::extract_metadata_from_rollout_with_cache_status(
        path, default_provider, false,
    ).await?;
    Ok(outcome.metadata)
}

pub async fn reconcile_rollout(
    context: Option<&codex_state::StateRuntime>,
    rollout_path: &Path,
    default_provider: &str,
    builder: Option<&ThreadMetadataBuilder>,
    items: &[RolloutItem],
    archived_only: Option<bool>,
) -> bool {
    let Some(ctx) = context else {
        return false;
    };
    if builder.is_some() || !items.is_empty() {
        return apply_rollout_items(
            Some(ctx),
            rollout_path,
            default_provider,
            builder,
            items,
            "reconcile_rollout",
            /*updated_at_override*/ None,
        )
        .await;
    }
    reconcile_rollout_from_file(
        ctx,
        rollout_path,
        default_provider,
        archived_only,
        /*populate_cache*/ false,
        None,
        &mut None,
    )
    .await
}

/// Numeric, opt-in detail for one search reconciliation. The caller supplies
/// the authoritative thread ID from its existing rollout identity check.
pub struct SearchReconciliationObservation {
    started: Instant,
    phase_started: Instant,
    phases_us: [u64; 6],
    step: usize,
    cache_hit: bool,
    already_current: bool,
    metadata_id: Option<ThreadId>,
    elapsed_us: u64,
}

impl SearchReconciliationObservation {
    fn new() -> Self {
        let started = Instant::now();
        Self {
            started,
            phase_started: started,
            phases_us: [0; 6],
            step: 1,
            cache_hit: false,
            already_current: false,
            metadata_id: None,
            elapsed_us: 0,
        }
    }

    fn end_phase(&mut self) {
        let now = Instant::now();
        if let Some(phase) = self.phases_us.get_mut(self.step - 1) {
            *phase = now.duration_since(self.phase_started).as_micros() as u64;
        }
        self.phase_started = now;
        self.elapsed_us = now.duration_since(self.started).as_micros() as u64;
    }

    fn advance(observation: &mut Option<Self>) {
        if let Some(observation) = observation {
            observation.end_phase();
            observation.step += 1;
        }
    }

    pub fn emit(self, success: bool, thread_id: Option<ThreadId>) {
        let [authority_us, extraction_us, projection_us, state_reconcile_us,
            location_repair_us, parent_edge_us] = self.phases_us;
        let thread_id = thread_id
            .filter(|id| self.metadata_id == Some(*id))
            .map(tracing::field::display);
        tracing::trace!(target: "codex_storage_search_phases",
            stage = "rollout_reconcile", success, thread_id,
            reconcile_step = self.step as u64, cache_hit = self.cache_hit,
            already_current = self.already_current,
            authority_us, extraction_us, projection_us, state_reconcile_us,
            location_repair_us, parent_edge_us, elapsed_us = self.elapsed_us);
    }
}

pub async fn reconcile_search_rollout(
    ctx: &codex_state::StateRuntime,
    rollout_path: &Path,
    default_provider: &str,
    archived: bool,
    observe: bool,
) -> (bool, Option<SearchReconciliationObservation>) {
    reconcile_search_rollout_matching(ctx, rollout_path, default_provider, archived, None, observe)
        .await
}

pub async fn reconcile_search_rollout_for_id(
    ctx: &codex_state::StateRuntime,
    rollout_path: &Path,
    default_provider: &str,
    archived: bool,
    id: ThreadId,
    observe: bool,
) -> (bool, Option<SearchReconciliationObservation>) {
    reconcile_search_rollout_matching(ctx, rollout_path, default_provider, archived, Some(id), observe)
        .await
}

async fn reconcile_search_rollout_matching(
    ctx: &codex_state::StateRuntime,
    rollout_path: &Path,
    default_provider: &str,
    archived: bool,
    expected_id: Option<ThreadId>,
    observe: bool,
) -> (bool, Option<SearchReconciliationObservation>) {
    let mut observation = observe.then(SearchReconciliationObservation::new);
    let succeeded = reconcile_rollout_from_file(
        ctx,
        rollout_path,
        default_provider,
        Some(archived),
        /*populate_cache*/ true,
        expected_id,
        &mut observation,
    )
    .await;
    if let Some(observation) = observation.as_mut() {
        observation.end_phase();
    }
    (succeeded, observation)
}

async fn reconcile_rollout_from_file(
    ctx: &codex_state::StateRuntime,
    rollout_path: &Path,
    default_provider: &str,
    archived_only: Option<bool>,
    populate_cache: bool,
    expected_id: Option<ThreadId>,
    observation: &mut Option<SearchReconciliationObservation>,
) -> bool {
    let (Ok(expected), Ok(source_version)) = (
        metadata::expected_thread_metadata_for_rollout(ctx, rollout_path).await,
        metadata::rollout_source_version(rollout_path).await,
    ) else {
        return false;
    };
    SearchReconciliationObservation::advance(observation);
    let (outcome, cache_hit) =
        match metadata::extract_metadata_from_rollout_with_cache_status(
            rollout_path,
            default_provider,
            populate_cache,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                warn!(
                    "state db reconcile_rollout extraction failed {}: {err}",
                    rollout_path.display()
                );
                return false;
            }
        };
    if let Some(observation) = observation.as_mut() {
        observation.cache_hit = cache_hit;
        observation.metadata_id = Some(outcome.metadata.id);
    }
    SearchReconciliationObservation::advance(observation);
    if expected_id.is_some_and(|id| id != outcome.metadata.id) {
        // Path identity changed after search admission. Never reconcile this
        // row into a lane belonging to a different canonical thread.
        return false;
    }
    let parent_thread_id = outcome.parent_thread_id;
    let mut metadata = outcome.metadata;
    metadata.cwd = normalize_cwd_for_state_db(&metadata.cwd);
    let mut already_current = false;
    if let (Some(_), Some(archived), Some(expected)) = (expected_id, archived_only, expected.as_ref())
        && ctx.can_observe_current_search_candidate(
            &metadata,
            expected,
            &source_version.0,
            archived,
        )
    {
        // Re-resolve the physical path (including compression transitions) and
        // check the catalog again after extraction. Any uncertainty uses the
        // normal writer-fenced reconciliation, not a cached page result.
        already_current = source_version.2.is_some()
            && ctx.get_thread(metadata.id).await.is_ok_and(|current| current.as_ref() == Some(expected))
            && metadata::rollout_source_version(rollout_path)
                .await
                .is_ok_and(|latest| latest == source_version);
    }
    if let Some(observation) = observation.as_mut() {
        observation.already_current = already_current;
    }
    if already_current {
        SearchReconciliationObservation::advance(observation);
        SearchReconciliationObservation::advance(observation);
        SearchReconciliationObservation::advance(observation);
    } else {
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
        SearchReconciliationObservation::advance(observation);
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
        SearchReconciliationObservation::advance(observation);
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
        SearchReconciliationObservation::advance(observation);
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
    SearchReconciliationObservation::advance(observation);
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
    // Full extraction below reads SessionMeta and owns provider resolution; a
    // separate metadata-line read would traverse the rollout twice.
    reconcile_rollout(
        Some(ctx),
        rollout_path,
        /*default_provider*/ "",
        /*builder*/ None,
        &[],
        archived_only,
    )
    .await;
}

/// Apply rollout items incrementally to SQLite.
#[allow(clippy::too_many_arguments)]
pub async fn apply_rollout_items(
    context: Option<&codex_state::StateRuntime>,
    rollout_path: &Path,
    default_provider: &str,
    builder: Option<&ThreadMetadataBuilder>,
    items: &[RolloutItem],
    stage: &str,
    updated_at_override: Option<DateTime<Utc>>,
) -> bool {
    let Some(ctx) = context else {
        return false;
    };
    let mut builder = match builder {
        Some(builder) => builder.clone(),
        None => match metadata::builder_from_items(items, rollout_path) {
            Some(builder) => builder,
            None => {
                warn!(
                    "state db apply_rollout_items missing builder during {stage}: {}",
                    rollout_path.display()
                );
                warn!("state db discrepancy during apply_rollout_items: {stage}, missing_builder");
                return false;
            }
        },
    };
    if builder.model_provider.is_none() {
        builder.model_provider = Some(default_provider.to_string());
    }
    builder.rollout_path = rollout_path.to_path_buf();
    builder.cwd = normalize_cwd_for_state_db(&builder.cwd);
    if let Err(err) = ctx
        .apply_rollout_items(&builder, items, updated_at_override)
        .await
    {
        warn!(
            "state db apply_rollout_items failed during {stage} for {}: {err}",
            rollout_path.display()
        );
        return false;
    }
    true
}

pub async fn touch_thread_updated_at(
    context: Option<&codex_state::StateRuntime>,
    thread_id: Option<ThreadId>,
    updated_at: DateTime<Utc>,
    stage: &str,
) -> bool {
    let Some(ctx) = context else {
        return false;
    };
    let Some(thread_id) = thread_id else {
        return false;
    };
    ctx.touch_thread_updated_at(thread_id, updated_at)
        .await
        .unwrap_or_else(|err| {
            warn!("state db touch_thread_updated_at failed during {stage} for {thread_id}: {err}");
            false
        })
}

