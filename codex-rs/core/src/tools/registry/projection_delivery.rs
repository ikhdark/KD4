//! Owns installing the model projection of a settled result.

use std::collections::BTreeSet;
use std::time::Instant;

use crate::tool_history::SourceDependencyV1;
use crate::tool_history::UNAVAILABLE_MODEL_PROJECTION;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::flat_tool_name;
use crate::tools::handlers::ParsedFunctionArguments;
use crate::tools::registry::output_projection::admission_tracking_enabled;
use crate::tools::registry::output_projection::prepare_model_projection;
use crate::tools::registry::output_projection::project_model_output;
use crate::tools::registry::output_projection::projection_admission_required;
use crate::tools::registry::output_projection::projection_is_provider_visible;
use crate::tools::registry::phase_timing::LifecyclePhase;
use crate::tools::registry::phase_timing::record_lifecycle_phase;
use crate::tools::registry::result::AnyToolResult;
use crate::tools::registry::unavailable_delivery::UnavailableModelProjectionOutput;
use crate::tools::tool_dispatch_trace::record_history_persistence;

pub(super) async fn deliver_model_projection(
    invocation: &ToolInvocation,
    mut result: AnyToolResult,
    parsed_function_arguments: Option<&ParsedFunctionArguments>,
    rewritten_source_dependencies: Option<BTreeSet<SourceDependencyV1>>,
    post_tool_workspace_mutated: bool,
) -> AnyToolResult {
    result.workspace_source_invalidated |= post_tool_workspace_mutated;
    let force_inline_carrier = result
        .deterministic_continuation_owner_key()
        .is_some_and(|owner_key| {
            !invocation
                .session
                .services
                .code_mode_service
                .owner_drained_continuation_snapshot(&owner_key)
                .is_empty()
        });
    let canonical_artifact_required = result.result.requires_canonical_artifact();
    let provider_visible = projection_is_provider_visible(&invocation.source);
    let projection_admission_required = projection_admission_required(
        &invocation.source,
        &invocation.tool_name,
        force_inline_carrier,
    );
    let admission_tracking_enabled = admission_tracking_enabled(
        &invocation.source,
        invocation
            .step_context
            .turn
            .config
            .completed_tool_history_projection,
    );
    let phase_started = Instant::now();
    let projection_input = prepare_model_projection(
        invocation,
        &mut result,
        parsed_function_arguments,
        rewritten_source_dependencies.as_ref(),
        force_inline_carrier,
        projection_admission_required,
    )
    .await;
    let admission_tracking_required =
        projection_admission_required && projection_input.is_some();
    let mut model_projection = match projection_input {
        Some(input) => project_model_output(input).await,
        None => None,
    };
    // The output predates PostToolUse. A hook's unknown write has
    // already invalidated registered reads; do not register this
    // delayed candidate as fresh after that invalidation.
    if post_tool_workspace_mutated
        && let Some(candidate) = model_projection.as_mut()
            .and_then(|projection| projection.candidate.as_mut())
        && (!candidate.source_dependencies.is_empty()
            || crate::tool_history::tool_observes_workspace(&candidate.tool_identity))
    {
        candidate.source_dependencies_current = false;
    }
    record_lifecycle_phase(invocation, LifecyclePhase::Projection, phase_started);
    if (canonical_artifact_required || admission_tracking_required)
        && model_projection.is_none()
    {
        tracing::error!(
            target: crate::tools::registry::LOG_TARGET,
            tool_name = %flat_tool_name(&invocation.tool_name),
            call_id = %invocation.call_id,
            "tool execution completed but its canonical result could not be preserved"
        );
        let model_visible = FunctionToolOutput::from_text(
            UNAVAILABLE_MODEL_PROJECTION.to_string(),
            Some(result.success_for_logging()),
        );
        result.result = Box::new(UnavailableModelProjectionOutput {
            original: result.result,
            model_visible,
        });
    }
    if let Some(projection) = &model_projection {
        projection.record_facts(invocation, provider_visible).await;
        if admission_tracking_enabled && let Some(candidate) = &projection.candidate {
            let phase_started = Instant::now();
            invocation
                .session
                .register_tool_history_candidate(candidate.clone())
                .await;
            record_history_persistence(phase_started.elapsed());
        }
    }
    result.install_model_projection(model_projection, rewritten_source_dependencies);
    result
}
