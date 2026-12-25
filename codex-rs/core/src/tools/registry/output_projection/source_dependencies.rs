//! Owns the source dependencies attached to a projected output.

use std::sync::Arc;

use crate::turn_timing::TurnTimingState;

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
    authoritative_override: Option<
        std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
    >,
    precomputed: Option<std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>>,
    fallback: F,
) -> std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>
where
    F: FnOnce() -> std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
{
    if let Some(source_dependencies) = authoritative_override {
        // A PreToolUse rewrite invalidates analysis of the original payload.
        // Count the final-payload analysis as fallback work even though it was
        // performed immediately after rebuilding the invocation.
        turn_timing_state
            .record_projection_source_dependencies_fallback_async()
            .await;
        return source_dependencies;
    }
    match precomputed {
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
