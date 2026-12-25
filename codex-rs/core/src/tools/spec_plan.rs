//! The order in which the tool router is planned.

mod code_mode;
mod collaboration;
mod inventory;
mod namespaces;
mod sources;
mod tool_search;
mod worker_exposure;

use crate::session::step_context::StepContext;
use crate::tools::exposure::ToolExposureIdentity;
use crate::tools::handlers::ToolSearchHandler;
use crate::tools::handlers::ToolSearchHandlerCache;
use codex_tools::builtin_specs::WaitAgentTimeoutOptions;
use crate::tools::registry::ToolExposure;
use crate::tools::registry::ToolRegistry;
use crate::tools::router::ToolRouter;
use crate::tools::router::ToolRouterParams;
use codex_mcp::ToolInfo;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_tools::ToolCall as ExtensionToolCall;
use codex_tools::ToolExecutor;
use codex_tools::ToolSpec;
use std::sync::Arc;
use tracing::instrument;
use tracing::warn;

use code_mode::prepend_code_mode_executors;
use collaboration::wait_agent_timeout_options;
use sources::add_tool_sources;
pub(crate) use sources::shell_approval_surface;
pub(crate) use namespaces::apply_fair_description_budget;
pub(crate) use tool_search::search_tool_enabled;
pub(crate) use tool_search::tool_search_cache_context;
pub(super) use inventory::REJECTED_TOOL_WARNING_PREFIX;
pub(super) use tool_search::registered_search_sources;
use inventory::PlannedTools;
use inventory::reserve_generated_control_names;
use inventory::retain_unique_planned_tool_names;
use namespaces::apply_namespace_description_budget;
use namespaces::merge_into_namespaces;
use namespaces::quarantine_conflicting_namespaces;
use tool_search::append_tool_search_executor;
use tool_search::promote_deferred_tools;
use worker_exposure::restrict_worker_tool_exposure;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

#[derive(Clone, Copy)]
struct CoreToolPlanContext<'a> {
    step_context: &'a StepContext,
    mcp_tools: Option<&'a [ToolInfo]>,
    deferred_mcp_tools: Option<&'a [ToolInfo]>,
    tool_suggest_candidates: Option<&'a [codex_tools::DiscoverablePluginInfo]>,
    extension_tool_executors: &'a [Arc<dyn ToolExecutor<ExtensionToolCall>>],
    dynamic_tools: &'a [DynamicToolSpec],
    tool_search_handler_cache: &'a ToolSearchHandlerCache,
    wait_agent_timeouts: WaitAgentTimeoutOptions,
    exposure_identity: &'a ToolExposureIdentity,
}

#[instrument(level = "trace", skip_all)]
pub(crate) fn build_tool_router(
    step_context: &StepContext,
    mut params: ToolRouterParams<'_>,
    tool_search_handler_cache: &ToolSearchHandlerCache,
) -> Result<ToolRouter, String> {
    params.exposure_identity.environment_ready = step_context.environments.primary().is_some();
    params.exposure_identity.shell_approval_surface =
        shell_approval_surface(step_context.turn.as_ref());
    let exposure_identity = params.exposure_identity.clone();
    let tool_suggest_candidates = params.tool_suggest_candidates.clone();
    let (model_visible_specs, registry, warnings, search_sources) =
        build_tool_specs_and_registry(step_context, params, tool_search_handler_cache)?;
    let mut router = ToolRouter::from_parts_with_prepared_search_sources(
        registry,
        model_visible_specs,
        warnings,
        exposure_identity,
        search_sources,
    )
    .with_planning_context(step_context.turn.as_ref());
    router.tool_suggest_candidates = tool_suggest_candidates;
    Ok(router)
}

/// Model-visible specs, their registry, build warnings, and prepared search sources.
type ToolSpecsAndRegistry = (
    Vec<ToolSpec>,
    ToolRegistry,
    Vec<String>,
    Option<(String, Arc<ToolSearchHandler>)>,
);

#[instrument(level = "trace", skip_all)]
fn build_tool_specs_and_registry(
    step_context: &StepContext,
    params: ToolRouterParams<'_>,
    tool_search_handler_cache: &ToolSearchHandlerCache,
) -> Result<ToolSpecsAndRegistry, String> {
    let turn_context = step_context.turn.as_ref();
    let ToolRouterParams {
        mcp_tools,
        deferred_mcp_tools,
        tool_suggest_candidates,
        extension_tool_executors,
        dynamic_tools,
        exposure_identity,
    } = params;
    let context = CoreToolPlanContext {
        step_context,
        mcp_tools: mcp_tools.as_deref(),
        deferred_mcp_tools: deferred_mcp_tools.as_deref(),
        tool_suggest_candidates: tool_suggest_candidates.as_deref(),
        extension_tool_executors: &extension_tool_executors,
        dynamic_tools,
        tool_search_handler_cache,
        wait_agent_timeouts: wait_agent_timeout_options(turn_context),
        exposure_identity: &exposure_identity,
    };
    let mut phases = crate::StartupPhaseLog::start("router_specs");
    let mut planned_tools = PlannedTools::default();
    add_tool_sources(&context, &mut planned_tools)?;
    restrict_worker_tool_exposure(
        turn_context,
        &mut planned_tools.runtimes,
        context.exposure_identity.worker_patch_exposed,
    );
    phases.mark("tool_sources");
    promote_deferred_tools(turn_context, &mut planned_tools);
    retain_unique_planned_tool_names(&mut planned_tools);
    quarantine_conflicting_namespaces(&mut planned_tools);

    apply_namespace_description_budget(&mut planned_tools);
    reserve_generated_control_names(turn_context, &mut planned_tools);
    phases.mark("inventory");
    let tool_search = append_tool_search_executor(&context, &mut planned_tools);
    phases.mark("tool_search");
    // Generated native controls take precedence before code mode captures its
    // catalog; final registry deduplication cannot repair an earlier snapshot.
    retain_unique_planned_tool_names(&mut planned_tools);
    prepend_code_mode_executors(&context, &mut planned_tools)?;
    phases.mark("code_mode");
    let (specs, registry, warnings) = build_model_visible_specs_and_registry(planned_tools);
    phases.mark("registry");
    let search_sources = tool_search.map(|(handler, indexes)| {
        let sources = registered_search_sources(&registry, Some((&handler, &indexes)));
        (sources, handler)
    });
    phases.mark("search_sources");
    Ok((specs, registry, warnings, search_sources))
}

#[instrument(level = "trace", skip_all)]
fn build_model_visible_specs_and_registry(
    mut planned_tools: PlannedTools,
) -> (Vec<ToolSpec>, ToolRegistry, Vec<String>) {
    retain_unique_planned_tool_names(&mut planned_tools);
    let PlannedTools { runtimes, warnings } = planned_tools;
    // Code Mode is the only execution route: the model sees only core-owned
    // top-level controls (`exec`, `wait`, user interaction and agent
    // coordination). Every other tool is nested.
    let specs = runtimes
        .iter()
        .filter(|runtime| runtime.exposure() == ToolExposure::DirectModelOnly)
        .map(|runtime| runtime.spec().clone())
        .collect::<Vec<_>>();

    let registry = ToolRegistry::from_unique_registered_tools(runtimes);
    let model_visible_specs = merge_into_namespaces(specs);

    (model_visible_specs, registry, warnings)
}
