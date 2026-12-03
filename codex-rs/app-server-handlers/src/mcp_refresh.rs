use crate::config_manager::ConfigManager;
use codex_core::CodexThread;
use codex_core::ThreadManager;
use codex_protocol::protocol::McpServerRefreshConfig;
use futures::StreamExt;
use std::io;
use std::sync::Arc;
use tracing::Instrument;
use tracing::warn;

fn refresh_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("CODEX_PLUGIN_REFRESH_TRACE")
        .is_some_and(|value| value == "1"))
}

fn refresh_trace_span(refresh_id: u64, thread_id: Option<codex_protocol::ThreadId>) -> tracing::Span {
    if !refresh_trace_enabled() {
        return tracing::Span::none();
    }
    let thread_id = thread_id.map(|id| id.to_string()).unwrap_or_default();
    tracing::info_span!(target: "codex_plugin_refresh", "plugin_refresh", refresh_id, %thread_id)
}

// Diagnostic correlation only; no authority or ordering decision uses this ID.
fn refresh_trace_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    if refresh_trace_enabled() {
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    } else {
        0
    }
}

const REFRESH_PLAN_CONCURRENCY: usize = 4;

#[expect(
    clippy::await_holding_invalid_type,
    reason = "The runtime-refresh owner spans capture and publication so an older plan cannot overwrite a newer batch"
)]
pub(crate) async fn queue_strict_refresh(
    thread_manager: &Arc<ThreadManager>,
    config_manager: &ConfigManager,
) -> io::Result<String> {
    let refresh_id = refresh_trace_id();
    let started = std::time::Instant::now();
    if refresh_trace_enabled() { tracing::info!(target: "codex_plugin_refresh", phase = "requested", refresh_id, config_generation = config_manager.policy_generation(), kind = "strict"); }
    let _refresh_guard = config_manager.lock_runtime_refresh().await;
    if refresh_trace_enabled() { tracing::info!(target: "codex_plugin_refresh", phase = "planning", refresh_id, config_generation = config_manager.policy_generation(), wait_us = started.elapsed().as_micros() as u64); }
    config_manager
        .load_latest_config(/*fallback_cwd*/ None)
        .await?;
    let mut threads = thread_manager.list_thread_ids().await.into_iter().enumerate();
    let plan = |index, thread_id| async move {
        let result = async {
            let thread = thread_manager
                .get_thread(thread_id)
                .await
                .map_err(|err| io::Error::other(format!("failed to load thread {thread_id}: {err}")))?;
            let config = build_refresh_config(thread.as_ref(), config_manager, false)
                .instrument(refresh_trace_span(refresh_id, Some(thread_id)))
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
    let request_id = uuid::Uuid::new_v4().to_string();
    for (_, _, config) in &mut refreshes {
        config.refresh_id = Some(request_id.clone());
    }
    thread_manager
        .queue_mcp_server_refreshes_atomically(refreshes)
        .instrument(refresh_trace_span(refresh_id, None))
        .await
        .map_err(|err| io::Error::other(format!("failed to queue MCP refresh batch: {err}")))?;
    if refresh_trace_enabled() { tracing::info!(target: "codex_plugin_refresh", phase = "queued", refresh_id, config_generation = config_manager.policy_generation(), elapsed_us = started.elapsed().as_micros() as u64); }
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
    let refresh_id = refresh_trace_id();
    let started = std::time::Instant::now();
    if refresh_trace_enabled() { tracing::info!(target: "codex_plugin_refresh", phase = "requested", refresh_id, config_generation = config_manager.policy_generation(), kind = "lifecycle"); }
    // Capture and publish under the same owner as strict/config refreshes. An
    // older invocation that starts late rebuilds from current accepted state;
    // a slow earlier plan cannot overwrite a newer completed batch.
    let _refresh_guard = config_manager.lock_runtime_refresh().await;
    if refresh_trace_enabled() { tracing::info!(target: "codex_plugin_refresh", phase = "planning", refresh_id, config_generation = config_manager.policy_generation(), wait_us = started.elapsed().as_micros() as u64); }
    let thread_ids = thread_manager.list_thread_ids().await;
    let mut plans = futures::stream::iter(thread_ids.into_iter().enumerate().map(|(index, thread_id)| async move {
        let result = async {
        let thread = thread_manager.get_thread(thread_id).await
            .map_err(|err| format!("failed to load thread {thread_id} for MCP refresh: {err}"))?;
        let config = build_refresh_config(thread.as_ref(), config_manager, true)
            .instrument(refresh_trace_span(refresh_id, Some(thread_id)))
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
    }).collect();
    if let Err(err) = thread_manager
        .queue_mcp_server_refreshes_atomically(refreshes)
        .instrument(refresh_trace_span(refresh_id, None))
        .await
    {
        warn!("failed to queue MCP refresh batch: {err}");
        return;
    }
    if refresh_trace_enabled() { tracing::info!(target: "codex_plugin_refresh", phase = "queued", refresh_id, config_generation = config_manager.policy_generation(), elapsed_us = started.elapsed().as_micros() as u64); }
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
) -> io::Result<McpServerRefreshConfig> {
    let thread_config = thread.config_for_project_discovery().await;
    let config = config_manager
        .load_latest_config_for_thread(thread_config.as_ref())
        .await?;
    let captured_generation = config_manager.policy_generation();
    let started = std::time::Instant::now();
    if refresh_trace_enabled() { tracing::info!(target: "codex_plugin_refresh", phase = "captured", config_generation = captured_generation); }
    if refresh_runtime_config {
        // Invalidation reloads bytes, not the loaded session's selected plugin
        // set or compiled hooks. Reuse the accepted user-layer/hooks owner,
        // preserving thread overrides and scoped hook run history.
        thread
            .refresh_runtime_config_features_after_discovery_invalidation(config.clone(), &[])
            .await;
    }
    let mcp_config = thread.runtime_mcp_config(&config).await;
    let mcp_servers = codex_mcp::configured_mcp_servers(&mcp_config);
    if refresh_trace_enabled() { tracing::info!(target: "codex_plugin_refresh", phase = "materialized", config_generation = captured_generation, current_generation = config_manager.policy_generation(), server_count = mcp_servers.len(), elapsed_us = started.elapsed().as_micros() as u64); }
    Ok(McpServerRefreshConfig {
        refresh_id: None,
        mcp_servers: serde_json::to_value(mcp_servers).map_err(io::Error::other)?,
        mcp_oauth_credentials_store_mode: serde_json::to_value(
            config.mcp_oauth_credentials_store_mode,
        )
        .map_err(io::Error::other)?,
        auth_keyring_backend_kind: serde_json::to_value(config.auth_keyring_backend_kind())
            .map_err(io::Error::other)?,
    })
}

