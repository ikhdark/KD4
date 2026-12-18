mod code_mode;
mod collaboration;
mod sources;

use std::collections::HashMap;
use crate::agent::task_capabilities::TypedToolClass;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::tools::exposure::AgentSurfaceStage;
use crate::tools::exposure::ToolExposureIdentity;
use crate::tools::handlers::CodeModeWaitHandler;
use crate::tools::handlers::McpHandler;
use crate::tools::handlers::ToolSearchHandler;
use crate::tools::handlers::ToolSearchHandlerCache;
use codex_tools::builtin_specs::WaitAgentTimeoutOptions;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::RegisteredTool;
use crate::tools::registry::ToolExposure;
use crate::tools::registry::ToolRegistry;
use crate::tools::router::ToolRouter;
use crate::tools::router::ToolRouterParams;
use codex_context_fragments::ModelContextBudget;
use codex_login::AuthManager;
use codex_mcp::ToolInfo;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::openai_models::InputModality;
use codex_protocol::protocol::SessionSource;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolCall as ExtensionToolCall;
use codex_tools::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_tools::default_namespace_description;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::sync::Arc;
use tracing::instrument;
use tracing::warn;

use code_mode::prepend_code_mode_executors;
use collaboration::wait_agent_timeout_options;
use sources::add_tool_sources;
pub(crate) use sources::shell_approval_surface;

const IMAGE_GEN_NAMESPACE: &str = "image_gen";
const IMAGEGEN_TOOL_NAME: &str = "imagegen";
pub(super) const REJECTED_TOOL_WARNING_PREFIX: &str = "Tool registration rejected (not callable): ";

#[derive(Default)]
struct PlannedTools {
    runtimes: Vec<RegisteredTool>,
    warnings: Vec<String>,
}

impl PlannedTools {
    fn reject_tool(&mut self, name: &ToolName, error: &dyn std::fmt::Display) {
        warn!(%name, %error, "tool registration rejected");
        // Diagnostic metadata only: never register a permissive replacement.
        let count = self
            .warnings
            .iter()
            .filter(|warning| warning.starts_with(REJECTED_TOOL_WARNING_PREFIX))
            .count();
        if count > 16 {
            return;
        }
        let warning = if count == 16 {
            format!(
                "{REJECTED_TOOL_WARNING_PREFIX}additional rejected tools omitted; see host logs."
            )
        } else {
            let bounded = |text: String, limit| {
                if text.len() <= limit {
                    text
                } else {
                    format!("{}…", &text[..text.floor_char_boundary(limit)])
                }
            };
            format!(
                "{REJECTED_TOOL_WARNING_PREFIX}{}: {}. Repair the installed contract; repeated discovery will not make it callable.",
                bounded(name.to_string(), 256),
                bounded(error.to_string(), 384)
            )
        };
        self.warnings.push(warning);
    }

    fn add_with_authorization_class<T>(&mut self, handler: T, class: TypedToolClass)
    where
        T: CoreToolRuntime + 'static,
    {
        self.runtimes
            .push(RegisteredTool::new(Arc::new(handler), class));
    }

    fn add_arc_with_exposure_and_authorization_class(
        &mut self,
        runtime: Arc<dyn CoreToolRuntime>,
        exposure: ToolExposure,
        class: TypedToolClass,
    ) {
        self.runtimes
            .push(RegisteredTool::with_exposure(runtime, exposure, class));
    }

    fn add_with_exposure_and_authorization_class<T>(
        &mut self,
        handler: T,
        exposure: ToolExposure,
        class: TypedToolClass,
    ) where
        T: CoreToolRuntime + 'static,
    {
        self.runtimes.push(RegisteredTool::with_exposure(
            Arc::new(handler),
            exposure,
            class,
        ));
    }

    fn add_mcp_runtime(&mut self, handler: McpHandler, exposure: ToolExposure, authority: String) {
        self.runtimes.push(
            RegisteredTool::with_exposure(
                Arc::new(handler),
                exposure,
                TypedToolClass::DynamicExternal,
            )
            .with_provider_authority(authority),
        );
    }

    fn runtimes(&self) -> &[RegisteredTool] {
        &self.runtimes
    }
}

#[derive(Clone, Copy)]
struct CoreToolPlanContext<'a> {
    step_context: &'a StepContext,
    mcp_tools: Option<&'a [ToolInfo]>,
    deferred_mcp_tools: Option<&'a [ToolInfo]>,
    tool_suggest_candidates: Option<&'a crate::tools::router::ToolSuggestCandidates>,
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
        tool_suggest_candidates: tool_suggest_candidates.as_ref(),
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
        // Reuse the handler's immutable inventory, including on a warm cache
        // hit. Generated-control collisions were removed before this inventory
        // was captured; final registration decides membership and lexical order.
        let entries = registry.manifest_entries();
        let infos = entries
            .into_iter()
            .filter(|tool| tool.exposure() == ToolExposure::Deferred)
            .filter_map(|tool| {
                indexes
                    .get(tool.tool_name())
                    .map(|index| &handler.search_infos()[*index])
                    .or_else(|| tool.search_info_ref())
                    .map(|info| (info, tool.authorization_class().native_capability_group()))
            })
            .collect::<Vec<_>>();
        let sources = if infos.is_empty() {
            String::new()
        } else {
            crate::tools::handlers::tool_search_spec::render_tool_search_sources(
                infos.iter().copied(),
            )
        };
        (sources, handler)
    });
    phases.mark("search_sources");
    Ok((specs, registry, warnings, search_sources))
}

fn promote_deferred_tools(turn_context: &TurnContext, planned_tools: &mut PlannedTools) {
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
            warn!("{warning}");
            planned_tools.warnings.push(warning);
            runtime.set_exposure(ToolExposure::Direct);
        }
    }
}

#[instrument(level = "trace", skip_all)]
fn build_model_visible_specs_and_registry(
    planned_tools: PlannedTools,
) -> (Vec<ToolSpec>, ToolRegistry, Vec<String>) {
    let PlannedTools {
        runtimes,
        mut warnings,
    } = planned_tools;
    let mut seen_tool_names = HashSet::new();
    let runtimes = runtimes
        .into_iter()
        .filter(|runtime| {
            retain_unique_tool_name(
                &mut seen_tool_names,
                runtime.tool_name().clone(),
                &mut warnings,
            )
        })
        .collect::<Vec<_>>();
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

fn retain_unique_tool_name(
    seen_tool_names: &mut HashSet<ToolName>,
    tool_name: ToolName,
    warnings: &mut Vec<String>,
) -> bool {
    if seen_tool_names.insert(tool_name.clone()) {
        return true;
    }

    let warning = format!(
        "Tool `{tool_name}` was not loaded because that name is already registered. Rename or disable the conflicting tool."
    );
    warn!("{warning}");
    warnings.push(warning);
    false
}

fn retain_unique_planned_tool_names(planned_tools: &mut PlannedTools) {
    let PlannedTools {
        runtimes,
        warnings,
    } = planned_tools;
    let mut seen_tool_names = HashSet::new();
    runtimes.retain(|runtime| {
        retain_unique_tool_name(&mut seen_tool_names, runtime.tool_name().clone(), warnings)
    });
}

fn reserve_generated_control_names(turn_context: &TurnContext, planned_tools: &mut PlannedTools) {
    let mut reserved = HashSet::from([
        ToolName::plain(codex_code_mode::PUBLIC_TOOL_NAME),
        CodeModeWaitHandler.tool_name(),
    ]);
    // Resolve code-mode collisions first: a displaced deferred tool must not
    // cause tool search to capture a contract absent from the final registry.
    let has_searchable_tools = planned_tools.runtimes.iter().any(|tool| {
        !reserved.contains(tool.tool_name())
            && tool.exposure() == ToolExposure::Deferred
            && tool.search_info_ref().is_some()
    });
    if search_tool_enabled(turn_context) && has_searchable_tools {
        reserved.insert(ToolName::plain(codex_tools::TOOL_SEARCH_TOOL_NAME));
    }
    let PlannedTools {
        runtimes, warnings, ..
    } = planned_tools;
    runtimes.retain(|tool| {
        retain_unique_tool_name(&mut reserved, tool.tool_name().clone(), warnings)
    });
}

fn apply_namespace_description_budget(planned_tools: &mut PlannedTools) {
    let mut namespace_order = Vec::new();
    let mut descriptions = BTreeMap::<String, String>::new();
    for spec in planned_tools
        .runtimes
        .iter()
        .map(RegisteredTool::spec)
    {
        let ToolSpec::Namespace(namespace) = spec else {
            continue;
        };
        if !descriptions.contains_key(&namespace.name) {
            namespace_order.push(namespace.name.clone());
            descriptions.insert(namespace.name.clone(), namespace.description.clone());
        } else if descriptions
            .get(&namespace.name)
            .is_some_and(|description| description.trim().is_empty())
            && !namespace.description.trim().is_empty()
        {
            descriptions.insert(namespace.name.clone(), namespace.description.clone());
        }
    }

    for namespace_name in &namespace_order {
        let Some(description) = descriptions.get_mut(namespace_name) else {
            unreachable!("collected namespace description");
        };
        if description.trim().is_empty() {
            *description = default_namespace_description(namespace_name);
        }
    }
    // Keep the authoritative guidance intact for lazy discovery and resolution.
    // Only the final model-visible projection applies the shared byte budget.

    for runtime in &mut planned_tools.runtimes {
        if let ToolSpec::Namespace(namespace) = runtime.spec()
            && let Some(description) = descriptions.get(&namespace.name)
            && &namespace.description != description
            && let ToolSpec::Namespace(namespace) = runtime.spec_mut()
        {
            namespace.description.clone_from(description);
        }
    }
}

pub(crate) fn apply_fair_description_budget(descriptions: &mut [String]) {
    if descriptions.is_empty() {
        return;
    }
    let mut budget = ModelContextBudget::default();
    let mut lengths = descriptions.iter().map(String::len).collect::<Vec<_>>();
    lengths.sort_unstable();
    let mut remaining_bytes = budget.remaining_bytes();
    let mut remaining_items = lengths.len();
    let mut per_item_cap = usize::MAX;
    for length in lengths {
        let fair_share = remaining_bytes / remaining_items;
        if length > fair_share {
            per_item_cap = fair_share;
            break;
        }
        remaining_bytes -= length;
        remaining_items -= 1;
    }

    for description in descriptions {
        *description = budget
            .take_up_to(description, per_item_cap)
            .unwrap_or_default()
            .into_owned();
    }
}

pub(crate) fn search_tool_enabled(turn_context: &TurnContext) -> bool {
    turn_context.model_info.supports_search_tool
}

pub(crate) fn active_collaboration_namespace(
    turn_context: &TurnContext,
    agent_surface_stage: AgentSurfaceStage,
) -> Option<&str> {
    if agent_surface_stage == AgentSurfaceStage::Prohibited {
        return None;
    }
    turn_context.config.multi_agent_v2.tool_namespace.as_deref()
}

fn standalone_image_generation_model_visible(turn_context: &TurnContext) -> bool {
    turn_context
        .auth_manager
        .as_deref()
        .is_some_and(AuthManager::has_auth)
        && turn_context
            .model_info
            .input_modalities
            .contains(&InputModality::Image)
}

/// The request manifest and the nested catalog need both hashes of every tool, and
/// each one serializes that tool's whole contract: the slowest step of a router build.
fn warm_tool_contract_hashes(executors: &[RegisteredTool]) {
    let threads = std::thread::available_parallelism().map_or(1, usize::from).min(8);
    std::thread::scope(|scope| {
        for chunk in executors.chunks(executors.len().div_ceil(threads).max(1)) {
            scope.spawn(move || {
                for executor in chunk {
                    executor.effective_contract_revision();
                    executor.canonical_spec_sha256();
                }
            });
        }
    });
}

#[instrument(level = "trace", skip_all, fields(tool_spec_count = specs.len()))]
fn merge_into_namespaces(specs: Vec<ToolSpec>) -> Vec<ToolSpec> {
    let conflicts = conflicting_namespace_metadata(specs.iter());
    let mut merged_specs = Vec::with_capacity(specs.len());
    let mut namespace_indices = BTreeMap::<String, usize>::new();
    for spec in specs {
        match spec {
            ToolSpec::Namespace(mut namespace) => {
                if conflicts.contains(&namespace.name) {
                    continue;
                }
                if let Some(index) = namespace_indices.get(&namespace.name).copied() {
                    let ToolSpec::Namespace(existing_namespace) = &mut merged_specs[index] else {
                        unreachable!("namespace index must point to a namespace spec");
                    };
                    if existing_namespace.description.trim().is_empty()
                        && !namespace.description.trim().is_empty()
                    {
                        existing_namespace.description = namespace.description;
                    }
                    existing_namespace.tools.append(&mut namespace.tools);
                    continue;
                }

                namespace_indices.insert(namespace.name.clone(), merged_specs.len());
                merged_specs.push(ToolSpec::Namespace(namespace));
            }
            spec => merged_specs.push(spec),
        }
    }

    for spec in &mut merged_specs {
        let ToolSpec::Namespace(namespace) = spec else {
            continue;
        };

        namespace.tools.sort_by(|left, right| match (left, right) {
            (
                ResponsesApiNamespaceTool::Function(left),
                ResponsesApiNamespaceTool::Function(right),
            ) => left.name.cmp(&right.name),
        });

        if namespace.description.trim().is_empty() {
            namespace.description = default_namespace_description(&namespace.name);
        }
    }

    let namespace_indices = merged_specs
        .iter()
        .enumerate()
        .filter_map(|(index, spec)| matches!(spec, ToolSpec::Namespace(_)).then_some(index))
        .collect::<Vec<_>>();
    let mut descriptions = namespace_indices
        .iter()
        .map(|&index| match &merged_specs[index] {
            ToolSpec::Namespace(namespace) => namespace.description.clone(),
            _ => unreachable!("collected namespace index"),
        })
        .collect::<Vec<_>>();
    apply_fair_description_budget(&mut descriptions);
    for (index, description) in namespace_indices.into_iter().zip(descriptions) {
        let ToolSpec::Namespace(namespace) = &mut merged_specs[index] else {
            unreachable!("collected namespace index");
        };
        namespace.description = description;
    }

    merged_specs
}

fn quarantine_conflicting_namespaces(planned: &mut PlannedTools) {
    let conflicts =
        conflicting_namespace_metadata(planned.runtimes.iter().map(RegisteredTool::spec));
    for name in &conflicts {
        planned.warnings.push(format!(
            "Namespace `{name}` was not loaded: conflicting descriptions."
        ));
    }
    let allowed =
        |spec: &ToolSpec| !matches!(spec, ToolSpec::Namespace(ns) if conflicts.contains(&ns.name));
    planned.runtimes.retain(|runtime| allowed(runtime.spec()));
}

fn conflicting_namespace_metadata<'a>(
    specs: impl IntoIterator<Item = &'a ToolSpec>,
) -> std::collections::BTreeSet<String> {
    let mut descriptions = BTreeMap::<&str, &str>::new();
    let mut conflicts = std::collections::BTreeSet::new();
    for spec in specs {
        if let ToolSpec::Namespace(namespace) = spec {
            let description = namespace.description.as_str();
            if description.trim().is_empty() {
                continue;
            }
            if descriptions
                .insert(&namespace.name, description)
                .is_some_and(|previous| previous != description)
            {
                conflicts.insert(namespace.name.clone());
            }
        }
    }
    conflicts
}

fn restrict_worker_tool_exposure(
    turn_context: &TurnContext,
    runtimes: &mut [RegisteredTool],
    patch_exposed: bool,
) {
    if !matches!(turn_context.session_source, SessionSource::SubAgent(_)) {
        return;
    }
    // Narrow advertisement only. Keep the registered runtime so stale direct
    // calls still reach assignment authorization, including terminal blockers.
    for tool in runtimes {
        let available = tool.authorization_class().available_to_subagents()
            && !matches!(tool.tool_name().name.as_str(), "spawn_agent" | "followup_task" | "set_agent_gate")
            && (tool.authorization_class() != TypedToolClass::StructuredEdit
                || tool.tool_name().name == "apply_patch");
        if !available {
            tool.set_exposure(ToolExposure::Hidden);
        } else if !patch_exposed && tool.tool_name().name == "apply_patch" {
            // A worker that authorization always refuses for apply_patch does not
            // advertise it; the runtime stays registered for the typed refusal.
            tool.set_exposure(ToolExposure::Hidden);
        }
    }
}

#[instrument(level = "trace", skip_all)]
fn append_tool_search_executor(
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
        "enumeration_complete": step_context.mcp_discovery_complete(),
        "mcp_generation": step_context.mcp.generation(),
        "exposure": exposure_identity,
        "permissions": turn_context.permission_profile,
        "approval": turn_context.approval_policy.value(),
        "environment_generation": step_context.environments.generation,
        "local_cwd": step_context.environments.cwd(),
        "local_ready": step_context.environments.primary().is_some(),
        "roots": step_context.selected_capability_roots.iter()
            .map(codex_exec_server::ResolvedSelectedCapabilityRoot::selected_root)
            .collect::<Vec<_>>(),
    })
}
