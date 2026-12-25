//! Owns the token limits applied to a projection, and whether its output exceeds them.

use codex_tools::ToolOutputProjectionMetadata;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_output_truncation::resolve_projected_output_limits;
use serde_json::Value;

use crate::tools::context::ToolInvocation;
use crate::tools::registry::output_projection::response_text::non_text_projection_token_cost;

pub(super) struct ProjectionLimits {
    pub(super) cell_token_limit: Option<usize>,
    pub(super) applied_token_limit: usize,
    pub(super) exceeds_limit: bool,
    pub(super) non_text_tokens: usize,
    pub(super) model_output_tokens: usize,
    pub(super) projection_truncated: bool,
}

pub(super) async fn resolve_limits(
    invocation: &ToolInvocation,
    metadata: &ToolOutputProjectionMetadata,
    spillable_text: &str,
    preserved_content: &[Value],
    force_inline_carrier: bool,
    admit_code_mode_output: bool,
) -> ProjectionLimits {
    let outcome = metadata.outcome.for_output_limit();
    let diagnostic_class = metadata.diagnostic_class;
    let requested_limit = metadata.requested_limit;
    // A cell's producer limit is a soft text request. Recovery controls
    // also need the same configured/context ceiling as the exec or wait.
    let cell_token_limit = if force_inline_carrier || admit_code_mode_output {
        let maximum = codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL;
        let configured = invocation.step_context.turn.config.tool_output_token_limit.unwrap_or(maximum);
        Some(invocation.step_context.model_output_token_limit(&invocation.session, maximum.min(configured)).await)
    } else {
        None
    };
    let hard_limit = if admit_code_mode_output || force_inline_carrier {
        invocation.step_context.model_output_token_limit(&invocation.session, crate::tools::context::RESULT_TOKEN_CEILING).await
    } else {
        crate::tools::context::direct_projection_limit(invocation).await
    };
    let limits =
        resolve_projected_output_limits(requested_limit, outcome, diagnostic_class, hard_limit);
    // This pass only decides whether canonical recovery is needed. The actual
    // projection is rendered below; constructing and discarding a truncated
    // copy here repeats the most expensive work on oversized results.
    let exceeds_limit =
        codex_utils_string::approx_token_count_exceeds(spillable_text, limits.applied_limit);
    let non_text_tokens = non_text_projection_token_cost(preserved_content);
    // Truncation already proves the canonical text exceeds the applied budget.
    // Avoid a second full-buffer token scan on the large-output path; the
    // canonical producer remains the accounting source for the artifact.
    let model_output_tokens = if exceeds_limit {
        limits.applied_limit.saturating_add(1)
    } else {
        approx_token_count(spillable_text)
    }
    .saturating_add(non_text_tokens);
    let projection_truncated = exceeds_limit || model_output_tokens > limits.applied_limit;
    // An owner result is the last host boundary for deterministic nested
    // continuations. Give that coherent packet the full model-safe budget so
    // retained continuation evidence is merged before the model is sampled
    // again. Ordinary per-result projection limits apply only after this
    // generation-level packet has been formed.
    let applied_token_limit = projection_packet_token_limit(
        force_inline_carrier,
        limits.applied_limit,
        limits.hard_limit,
    );
    ProjectionLimits {
        cell_token_limit,
        applied_token_limit,
        exceeds_limit,
        non_text_tokens,
        model_output_tokens,
        projection_truncated,
    }
}

fn projection_packet_token_limit(
    has_owner_drained_continuations: bool,
    ordinary_limit: usize,
    hard_limit: usize,
) -> usize {
    if has_owner_drained_continuations {
        hard_limit
    } else {
        ordinary_limit
    }
}
