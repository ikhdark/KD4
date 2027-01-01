//! Owns registering deferred tools for discovery.

use std::collections::HashMap;
use std::sync::Arc;

use codex_tools::ToolName;
use tracing::instrument;
use tracing::warn;

use crate::agent::task_capabilities::TypedToolClass;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::tools::exposure::ToolExposureIdentity;
use crate::tools::handlers::ToolSearchHandler;
use crate::tools::registry::RegisteredTool;
use crate::tools::registry::ToolExposure;
use crate::tools::registry::ToolRegistry;
use super::CoreToolPlanContext;
use super::inventory::PlannedTools;

/// Final registration determines membership and lexical order. Prefer the
/// prepared handler's immutable metadata on both fresh and warm cache hits.
pub(in crate::tools) fn registered_search_sources(
    registry: &ToolRegistry,
    prepared: Option<(&ToolSearchHandler, &HashMap<ToolName, usize>)>,
) -> String {
    let tools = registry.manifest_entries();
    let infos = tools
        .iter()
        .filter(|tool| tool.exposure() == ToolExposure::Deferred)
        .filter_map(|tool| {
            let info = prepared
                .and_then(|(handler, indexes)| {
                    indexes.get(tool.tool_name()).map(|index| &handler.search_infos()[*index])
                })
                .or_else(|| tool.search_info_ref())?;
            Some((info, tool.authorization_class().native_capability_group()))
        });
    let mut sources = crate::tools::handlers::tool_search_spec::render_tool_search_sources(infos);
    if let Some(notice) = super::worker_exposure::worker_eligibility_notice(&tools) {
        if !sources.is_empty() {
            sources.push('\n');
        }
        sources.push_str(&notice);
    }
    sources
}

pub(super) fn promote_deferred_tools(turn_context: &TurnContext, planned_tools: &mut PlannedTools) {
    let search_enabled = search_tool_enabled(turn_context);
    for runtime in &mut planned_tools.runtimes {
        if runtime.exposure() != ToolExposure::Deferred {
            continue;
        }
        if !search_enabled {
            runtime.set_exposure(ToolExposure::Direct);
        } else if runtime.search_info_ref().is_none() {
            let warning = format!(
                "Tool `{}` was promoted to direct exposure because its deferred runtime has no search metadata.",
                runtime.tool_name()
            );
            warn!(target: super::LOG_TARGET, "{warning}");
            planned_tools.warnings.push(warning);
            runtime.set_exposure(ToolExposure::Direct);
        }
    }
}

pub(crate) fn search_tool_enabled(turn_context: &TurnContext) -> bool {
    turn_context.model_info.supports_search_tool
}

#[instrument(target = "codex_core::tools::spec_plan", level = "trace", skip_all)]
pub(super) fn append_tool_search_executor(
    context: &CoreToolPlanContext<'_>,
    planned_tools: &mut PlannedTools,
) -> Option<(Arc<ToolSearchHandler>, HashMap<ToolName, usize>)> {
    let turn_context = context.step_context.turn.as_ref();
    if !search_tool_enabled(turn_context) {
        return None;
    }

    let (names, search_infos): (Vec<_>, Vec<_>) = planned_tools
        .runtimes()
        .iter()
        .filter(|executor| executor.exposure() == ToolExposure::Deferred)
        .filter_map(|tool| Some((tool.tool_name().clone(), tool.search_info()?)))
        .unzip();
    if search_infos.is_empty() {
        return None;
    }

    let cache_context = tool_search_cache_context(context.step_context, context.exposure_identity);
    let handler = context
        .tool_search_handler_cache
        .get_or_build(search_infos, cache_context);
    planned_tools.runtimes.insert(
        0,
        RegisteredTool::new(handler.clone(), TypedToolClass::ReadSearch),
    );
    Some((
        handler,
        names
            .into_iter()
            .enumerate()
            .map(|(index, name)| (name, index))
            .collect(),
    ))
}

/// Inventory equality does not prove discovery completeness or access scope.
pub(crate) fn tool_search_cache_context(
    step_context: &StepContext,
    exposure_identity: &ToolExposureIdentity,
) -> serde_json::Value {
    let turn_context = step_context.turn.as_ref();
    serde_json::json!({
        "inventory_gaps": step_context.mcp_discovery_gaps(),
        "worker_scope": turn_context.session_source.is_non_root_agent(),
        "mcp_generation": step_context.mcp.generation(),
        "exposure": exposure_identity,
        "approval": turn_context.approval_policy.value(),
        "environment_generation": step_context.environments.generation,
        "local_cwd": step_context.environments.cwd(),
        "local_ready": step_context.environments.primary().is_some(),
    })
}
