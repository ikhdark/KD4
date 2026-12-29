//! Plans and atomically queues strict and lifecycle MCP refresh batches.
use crate::config_manager::ConfigManager;
use codex_core::CodexThread;
use codex_core::ThreadManager;
use codex_core::config::Config;
use codex_protocol::timing::observations;
use futures::StreamExt;
use std::io;
use std::sync::Arc;
use tracing::warn;

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum RefreshKind {
    Strict,
    Lifecycle,
}

// One local span per batch, not per thread.
fn observe_batch(kind: RefreshKind) -> observations::Span {
    observations::Span::start_queued(
        "plugin_refresh_batch",
        "",
        "",
        &observations::next_instance().to_string(),
        serde_json::json!({ "kind": kind }),
    )
}

// Early returns and cancellation use the journal's abandoned outcome. A
// queued batch need not include every target and does not imply application.
fn observe_queued(batch: observations::Span, wait_us: u64, targets: usize, queued: usize) {
    batch.finish("queued", serde_json::json!({
        "lock_wait_us": wait_us,
        "target_count": targets,
        "queued_count": queued,
    }));
}

const REFRESH_PLAN_CONCURRENCY: usize = 4;

fn refresh_not_queued(err: &impl std::fmt::Display) -> String {
    format!("failed to queue MCP refresh batch: {err}")
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "The runtime-refresh owner spans capture and publication so an older plan cannot overwrite a newer batch"
)]
pub(crate) async fn queue_strict_refresh(
    thread_manager: &Arc<ThreadManager>,
    config_manager: &ConfigManager,
) -> io::Result<String> {
    let batch = observe_batch(RefreshKind::Strict);
    let lock_started = std::time::Instant::now();
    let _refresh_guard = config_manager.lock_runtime_refresh().await;
    let wait_us = lock_started.elapsed().as_micros() as u64;
    // Explicit reload admits external edits. Fence both ready entries and reads
    // that started before the request, unlike a plugin-only cache discard.
    config_manager.invalidate_load_cache();
    thread_manager.plugins_manager().clear_cache();
    let generation = config_manager.policy_generation();
    config_manager
        .load_latest_config(/*fallback_cwd*/ None)
        .await?;
    let mut threads = thread_manager.list_thread_ids().await.into_iter().enumerate();
    let targets = threads.len();
    let plan = |index, thread_id| async move {
        let result = async {
            let thread = thread_manager
                .get_thread(thread_id)
                .await
                .map_err(|err| io::Error::other(format!("failed to load thread {thread_id}: {err}")))?;
            let config = build_refresh_config(thread.as_ref(), config_manager, false)
                .await?;
            Ok::<_, io::Error>((thread_id, thread, config))
        }
        .await;
        (index, result)
    };
    let mut plans = futures::stream::FuturesUnordered::new();
    let mut pending = std::collections::BTreeMap::new();
    let mut ready = std::collections::BTreeMap::new();
    let mut refreshes = Vec::new();
    let mut next_index = 0;
    let mut failed = false;
    loop {
        // Fill only after inspecting the preceding completion. A failure
        // makes all higher-index work irrelevant, even if an earlier plan
        // still needs to finish to determine which error to report.
        while !failed && plans.len() + ready.len() < REFRESH_PLAN_CONCURRENCY {
            let Some((index, thread_id)) = threads.next() else {
                break;
            };
            let (abort, registration) = futures::future::AbortHandle::new_pair();
            pending.insert(index, abort);
            plans.push(futures::future::Abortable::new(plan(index, thread_id), registration));
        }
        let Some(completion) = plans.next().await else {
            break;
        };
        let Ok((index, result)) = completion else {
            continue;
        };
        pending.remove(&index);
        if result.is_err() {
            failed = true;
            for (_, abort) in pending.split_off(&(index + 1)) {
                abort.abort();
            }
            drop(ready.split_off(&(index + 1)));
        }
        ready.insert(index, result);
        while let Some(result) = ready.remove(&next_index) {
            refreshes.push(result?);
            next_index += 1;
        }
    }
    config_manager.validate_policy_generation(generation)?;
    let request_id = uuid::Uuid::new_v4().to_string();
    for (_, _, config) in &mut refreshes {
        config.0 = Some(request_id.clone());
    }
    let queued = refreshes.len();
    thread_manager
        .queue_mcp_server_refreshes_atomically(refreshes)
        .await
        .map_err(|err| io::Error::other(refresh_not_queued(&err)))?;
    observe_queued(batch, wait_us, targets, queued);
    Ok(request_id)
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "The runtime-refresh owner spans capture and publication so an older plan cannot overwrite a newer batch"
)]
async fn queue_best_effort_refresh_owned(
    thread_manager: &Arc<ThreadManager>,
    config_manager: &ConfigManager,
) {
    let batch = observe_batch(RefreshKind::Lifecycle);
    // Capture and publish under the same owner as strict/config refreshes. An
    // older invocation that starts late rebuilds from current accepted state;
    // a slow earlier plan cannot overwrite a newer completed batch.
    let lock_started = std::time::Instant::now();
    let _refresh_guard = config_manager.lock_runtime_refresh().await;
    let wait_us = lock_started.elapsed().as_micros() as u64;
    let thread_ids = thread_manager.list_thread_ids().await;
    let targets = thread_ids.len();
    let mut plans = futures::stream::iter(thread_ids.into_iter().enumerate().map(|(index, thread_id)| async move {
        let result = async {
        let thread = thread_manager.get_thread(thread_id).await
            .map_err(|err| format!("failed to load thread {thread_id} for MCP refresh: {err}"))?;
        let config = build_refresh_config(thread.as_ref(), config_manager, true)
            .await
            .map_err(|err| format!("failed to build MCP refresh config for thread {thread_id}: {err}"))?;
        Ok::<_, String>((thread_id, thread, config))
        }.await;
        (index, result)
    }))
    .buffer_unordered(REFRESH_PLAN_CONCURRENCY)
    .collect::<Vec<_>>()
    .await;
    plans.sort_by_key(|(index, _)| *index);
    let refreshes = plans.into_iter().filter_map(|(_, plan)| match plan {
        Ok(plan) => Some(plan),
        Err(err) => { warn!("{err}"); None }
    }).collect::<Vec<_>>();
    let queued = refreshes.len();
    if let Err(err) = thread_manager
        .queue_mcp_server_refreshes_atomically(refreshes)
        .await
    {
        warn!("{}", refresh_not_queued(&err));
        return;
    }
    observe_queued(batch, wait_us, targets, queued);
}

pub(crate) async fn queue_best_effort_refresh(
    thread_manager: &Arc<ThreadManager>,
    config_manager: &ConfigManager,
) {
    let thread_manager = Arc::clone(thread_manager);
    let config_manager = config_manager.clone();
    // Runtime feature reconciliation mutates live state while materializing
    // plans. Once admitted, its owner must finish publication even if the
    // lifecycle caller is canceled.
    if let Err(error) = tokio::spawn(async move {
        queue_best_effort_refresh_owned(&thread_manager, &config_manager).await;
    }).await {
        warn!("MCP reconciliation owner failed: {error}");
    }
}

async fn build_refresh_config(
    thread: &CodexThread,
    config_manager: &ConfigManager,
    refresh_runtime_config: bool,
) -> io::Result<(Option<String>, Config)> {
    let thread_config = thread.config_for_project_discovery().await;
    let config = config_manager
        .load_latest_config_for_thread(thread_config.as_ref())
        .await?;
    if refresh_runtime_config {
        // Invalidation reloads bytes, not the loaded session's selected plugin
        // set or compiled hooks. Reuse the accepted user-layer/hooks owner,
        // preserving thread overrides and scoped hook run history.
        thread
            .try_refresh_runtime_config_features_after_discovery_invalidation(config.clone(), &[])
            .await?;
    }
    Ok((None, config))
}

