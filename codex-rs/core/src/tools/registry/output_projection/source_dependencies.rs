//! Owns the source dependencies attached to a projected output.

use std::sync::Arc;

use crate::turn_timing::TurnTimingState;
use crate::tools::context::ToolInvocation;
use crate::tools::flat_tool_name;
use crate::tools::handlers::ParsedFunctionArguments;

tokio::task_local! {
    static PRECOMPUTED_PROJECTION_SOURCE_DEPENDENCIES:
        std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>;
}

pub(crate) async fn with_precomputed_projection_source_dependencies<F>(
    source_dependencies: Option<
        std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
    >,
    future: F,
) -> F::Output
where
    F: std::future::Future,
{
    match source_dependencies {
        Some(source_dependencies) => {
            PRECOMPUTED_PROJECTION_SOURCE_DEPENDENCIES
                .scope(source_dependencies, future)
                .await
        }
        None => future.await,
    }
}

pub(crate) fn precomputed_projection_source_dependencies()
-> Option<std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>> {
    PRECOMPUTED_PROJECTION_SOURCE_DEPENDENCIES
        .try_with(Clone::clone)
        .ok()
}

pub(super) async fn resolve_projection_source_dependencies<F>(
    turn_timing_state: &Arc<TurnTimingState>,
    fallback: F,
) -> std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>
where
    F: FnOnce() -> std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
{
    match precomputed_projection_source_dependencies() {
        Some(source_dependencies) => {
            turn_timing_state
                .record_projection_source_dependencies_reuse_async()
                .await;
            source_dependencies
        }
        None => {
            turn_timing_state
                .record_projection_source_dependencies_fallback_async()
                .await;
            fallback()
        }
    }
}

pub(super) async fn resolve_dependencies(
    invocation: &ToolInvocation,
    parsed_function_arguments: Option<&ParsedFunctionArguments>,
) -> std::collections::BTreeSet<crate::tool_history::SourceDependencyV1> {
    resolve_projection_source_dependencies(
        &invocation.step_context.turn.turn_timing_state,
        || sources_named_by(invocation, parsed_function_arguments),
    )
    .await
}

/// What a call reads, before its output is projected.
pub(in crate::tools::registry) fn call_sources(
    invocation: &ToolInvocation,
    parsed_function_arguments: Option<&ParsedFunctionArguments>,
) -> std::collections::BTreeSet<crate::tool_history::SourceDependencyV1> {
    precomputed_projection_source_dependencies()
        .unwrap_or_else(|| sources_named_by(invocation, parsed_function_arguments))
}

fn sources_named_by(
    invocation: &ToolInvocation,
    parsed_function_arguments: Option<&ParsedFunctionArguments>,
) -> std::collections::BTreeSet<crate::tool_history::SourceDependencyV1> {
    let native_cwd = crate::tools::parallel::native_workspace_analysis_cwd(
        &invocation.step_context, &invocation.payload,
    );
    crate::tool_history::source_dependencies_for_tool_call_with_parsed_arguments(
        flat_tool_name(&invocation.tool_name).as_ref(),
        &invocation.payload,
        parsed_function_arguments.and_then(|parsed| parsed.value().ok()),
        native_cwd.as_ref()
            .unwrap_or(&invocation.step_context.turn.config.cwd).as_path(),
        native_cwd.is_some(),
    )
}
