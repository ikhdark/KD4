//! Finds the dispatch timing that belongs to the running task.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use super::ToolDispatchTiming;

tokio::task_local! {
    static ACTIVE_TOOL_DISPATCH_TIMING: Arc<ToolDispatchTiming>;
    static ACTIVE_TOOL_BLOCKING_TIMING: Arc<ToolDispatchTiming>;
}

pub async fn scope_tool_dispatch_timing<F>(
    timing: Arc<ToolDispatchTiming>,
    future: F,
) -> F::Output
where
    F: Future,
{
    let observation = codex_utils_pty::process_observation::ProcessObservationContext::new(
        Arc::clone(&timing.process_observations),
        timing.execution_id.0.clone(),
    );
    observation
        .scope(ACTIVE_TOOL_DISPATCH_TIMING.scope(timing, future))
        .await
}

pub fn record_authorization_state_coordination(duration: Duration) {
    let _ = ACTIVE_TOOL_DISPATCH_TIMING.try_with(|timing| {
        timing.record_authorization_state_coordination(duration);
    });
}

pub fn mark_tool_handler_entry() {
    let _ = ACTIVE_TOOL_DISPATCH_TIMING.try_with(|timing| timing.mark_handler_entry());
}

pub fn mark_tool_handler_exit() {
    let _ = ACTIVE_TOOL_DISPATCH_TIMING.try_with(|timing| timing.mark_handler_exit());
}

pub fn mark_exec_process_spawned() {
    let _ = ACTIVE_TOOL_DISPATCH_TIMING.try_with(|timing| timing.mark_exec_process_spawned());
}

pub fn mark_exec_process_exited() {
    let _ = ACTIVE_TOOL_DISPATCH_TIMING.try_with(|timing| timing.mark_exec_process_exited());
}

pub fn record_exec_cleanup_state(
    background_process_expected: bool,
    running_process_after_cleanup: bool,
) {
    let _ = ACTIVE_TOOL_DISPATCH_TIMING.try_with(|timing| {
        timing
            .record_exec_cleanup_state(background_process_expected, running_process_after_cleanup);
    });
}

pub fn active_tool_dispatch_timing() -> Option<Arc<ToolDispatchTiming>> {
    ACTIVE_TOOL_DISPATCH_TIMING.try_with(Arc::clone).ok()
}

/// Instrument the existing await without changing admission or lock ordering.
pub async fn observe_resource_wait<F: Future>(resource: &str, future: F) -> F::Output {
    if let Some(timing) = ACTIVE_TOOL_BLOCKING_TIMING.try_with(Arc::clone).ok()
        .or_else(active_tool_dispatch_timing)
        && let Some(turn) = timing.turn_timing_state()
    {
        turn.observe_wait(
            &timing.execution_id().0,
            resource,
            codex_protocol::timing::TurnTimingBlockingCategory::ResourceContention,
            future,
        ).await
    } else {
        future.await
    }
}

/// Admission runs before handler/process observation. Scope only blocking
/// attribution here so baseline/Git processes do not become tool execution.
pub async fn scope_tool_blocking_timing<F: Future>(
    timing: Arc<ToolDispatchTiming>, future: F,
) -> F::Output {
    ACTIVE_TOOL_BLOCKING_TIMING.scope(timing, future).await
}

macro_rules! record_phase {
    ($name:ident, $method:ident) => {
        pub fn $name(duration: Duration) {
            let _ = ACTIVE_TOOL_DISPATCH_TIMING.try_with(|timing| timing.$method(duration));
        }
    };
}

record_phase!(record_pre_tool_hook, record_pre_tool_hook);

record_phase!(record_post_tool_hook, record_post_tool_hook);

record_phase!(record_output_projection, record_output_projection);

record_phase!(record_history_persistence, record_history_persistence);
