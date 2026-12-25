//! Owns the duration metric of each registry phase.

use std::time::Instant;

use codex_otel::TOOL_LIFECYCLE_PHASE_DURATION_METRIC;

use crate::tools::context::ToolInvocation;
use crate::tools::flat_tool_name;
use crate::tools::tool_dispatch_trace::record_output_projection;
use crate::tools::tool_dispatch_trace::record_post_tool_hook;
use crate::tools::tool_dispatch_trace::record_pre_tool_hook;

#[derive(Clone, Copy)]
pub(super) enum LifecyclePhase {
    NotifyStart,
    PreHooks,
    Handler,
    PostHooks,
    AdditionalContext,
    Projection,
    NotifyFinish,
}

pub(super) fn record_lifecycle_phase(invocation: &ToolInvocation, phase: LifecyclePhase, started: Instant) {
    let tool_name = flat_tool_name(&invocation.tool_name);
    let elapsed = started.elapsed();
    let label = match phase {
        LifecyclePhase::NotifyStart => "notify_start",
        LifecyclePhase::PreHooks => "pre_hooks",
        LifecyclePhase::Handler => "handler",
        LifecyclePhase::PostHooks => "post_hooks",
        LifecyclePhase::AdditionalContext => "additional_context",
        LifecyclePhase::Projection => "projection",
        LifecyclePhase::NotifyFinish => "notify_finish",
    };
    invocation
        .step_context
        .turn
        .session_telemetry
        .record_duration(
            TOOL_LIFECYCLE_PHASE_DURATION_METRIC,
            elapsed,
            &[("phase", label), ("tool", tool_name.as_ref())],
        );
    match phase {
        LifecyclePhase::PreHooks => record_pre_tool_hook(elapsed),
        LifecyclePhase::PostHooks => record_post_tool_hook(elapsed),
        LifecyclePhase::Projection => record_output_projection(elapsed),
        LifecyclePhase::NotifyStart
        | LifecyclePhase::Handler
        | LifecyclePhase::AdditionalContext
        | LifecyclePhase::NotifyFinish => {}
    }
}
