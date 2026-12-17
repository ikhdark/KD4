
use std::collections::HashMap;

use crate::agent::task_capabilities::TypedToolClass;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::tools::code_mode::execute_spec::create_code_mode_tool;
use crate::tools::context::ToolInvocation;
use crate::tools::exposure::AgentSurfaceStage;
use crate::tools::exposure::ToolExposureIdentity;
use crate::tools::handlers::ApplyPatchHandler;
use crate::tools::handlers::CanonicalPathsHandler;
use crate::tools::handlers::CargoWorkspaceHandler;
use crate::tools::handlers::ChecksumFileHandler;
use crate::tools::handlers::ClassifyPathsHandler;
use crate::tools::handlers::CodeModeExecuteHandler;
use crate::tools::handlers::CodeModeWaitHandler;
use crate::tools::handlers::CompareArtifactsHandler;
use crate::tools::handlers::DynamicToolHandler;
use crate::tools::handlers::ExecCommandHandler;
use crate::tools::handlers::ExecCommandHandlerOptions;
use crate::tools::handlers::GitBlameHandler;
use crate::tools::handlers::LineEndingDiagnosticsHandler;
use crate::tools::handlers::LineMapHandler;
use crate::tools::handlers::ListAvailablePluginsToInstallHandler;
use crate::tools::handlers::ListFilesHandler;
use crate::tools::handlers::ListMcpResourcesHandler;
use crate::tools::handlers::LookupExecutableHandler;
use crate::tools::handlers::McpHandler;
use crate::tools::handlers::PlanHandler;
use crate::tools::handlers::ReadFileHandler;
use crate::tools::handlers::ReadMcpResourceHandler;
use crate::tools::handlers::ReadToolOutputHandler;
use crate::tools::handlers::RequestPluginInstallHandler;
use crate::tools::handlers::RequestUserInputHandler;
use crate::tools::handlers::ToolSearchHandler;
use crate::tools::handlers::ToolSearchHandlerCache;
use crate::tools::handlers::ViewImageHandler;
use crate::tools::handlers::WaitForEnvironmentHandler;
use crate::tools::handlers::WriteStdinHandler;
use crate::tools::handlers::allows_inline_sandbox_approval;
use crate::tools::handlers::extension_tools::ExtensionToolAdapter;






use crate::tools::handlers::multi_agents_spec::SpawnAgentToolOptions;
use crate::tools::handlers::multi_agents_spec::WaitAgentTimeoutOptions;
use crate::tools::handlers::multi_agents_v2::AbandonAgentTaskHandler;
use crate::tools::handlers::multi_agents_v2::AgentLockHandler;
use crate::tools::handlers::multi_agents_v2::AmendAgentTaskHandler;
use crate::tools::handlers::multi_agents_v2::FollowupTaskHandler as FollowupTaskHandlerV2;
use crate::tools::handlers::multi_agents_v2::GetAgentTaskHandler;
use crate::tools::handlers::multi_agents_v2::GetAgentPartialResultHandler;
use crate::tools::handlers::multi_agents_v2::GroupAgentFindingsHandler;
use crate::tools::handlers::multi_agents_v2::PublishAgentPartialResultHandler;
use crate::tools::handlers::multi_agents_v2::DeclareEditIntentsHandler;
use crate::tools::handlers::multi_agents_v2::InterruptAgentHandler;
use crate::tools::handlers::multi_agents_v2::ListAgentsHandler as ListAgentsHandlerV2;
use crate::tools::handlers::multi_agents_v2::SendMessageHandler as SendMessageHandlerV2;
use crate::tools::handlers::multi_agents_v2::SetAgentGateHandler;
use crate::tools::handlers::multi_agents_v2::SpawnAgentHandler as SpawnAgentHandlerV2;
use crate::tools::handlers::multi_agents_v2::SubmitAgentReceiptHandler;
use crate::tools::handlers::multi_agents_v2::WaitAgentHandler as WaitAgentHandlerV2;
use crate::tools::handlers::multi_agents_v2::WaiveAgentGateHandler;
use crate::tools::handlers::view_image_spec::ViewImageToolOptions;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::RegisteredTool;
use crate::tools::registry::ToolExposure;
use crate::tools::registry::ToolRegistry;
use crate::tools::router::ToolRouter;
use crate::tools::router::ToolRouterParams;
use codex_context_fragments::ModelContextBudget;
use codex_login::AuthManager;
use codex_mcp::ToolInfo;
use codex_protocol::dynamic_tools::DynamicToolNamespaceTool;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::openai_models::InputModality;
use codex_protocol::protocol::SessionSource;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolCall as ExtensionToolCall;
use codex_tools::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSpec;
use codex_tools::can_request_original_image_detail;
use codex_tools::collect_request_plugin_install_entries;
use codex_tools::default_namespace_description;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::sync::Arc;
use tracing::instrument;
use tracing::warn;

const MULTI_AGENT_V2_NAMESPACE_DESCRIPTION: &str = "Tools for spawning and managing sub-agents.";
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

fn wait_agent_timeout_options(turn_context: &TurnContext) -> WaitAgentTimeoutOptions {
    WaitAgentTimeoutOptions {
        default_timeout_ms: turn_context.config.multi_agent_v2.default_wait_timeout_ms,
        min_timeout_ms: turn_context.config.multi_agent_v2.min_wait_timeout_ms,
        max_timeout_ms: turn_context.config.multi_agent_v2.max_wait_timeout_ms,
    }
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

fn build_code_mode_executors(
    turn_context: &TurnContext,
    scoped_read_only_assignment: bool,
    executors: &[RegisteredTool],
) -> Result<Vec<Arc<dyn CoreToolRuntime>>, String> {
    let mut code_mode_nested_tool_specs = Vec::new();
    let mut deferred_code_mode_nested_tool_specs = Vec::new();
    let mut eager_nested_tool_definitions = Vec::new();
    let read_task_eager_only = scoped_read_only_assignment;
    let mut direct_only_tool_names = Vec::new();
    let mut has_nested_apply_patch = false;
    let mut has_nested_list_files = false;
    let mut has_nested_file_search = false;
    let mut lazy_builtin_tool_names = Vec::new();
    let mut canonical_input_schemas = HashMap::new();
    let mut effective_contract_revisions = HashMap::new();
    let mut phases = crate::StartupPhaseLog::start("router_code_mode");
    warm_tool_contract_hashes(executors);
    phases.mark("contract_hashes");
    for executor in executors {
        let exposure = executor.exposure();
        if exposure == ToolExposure::DirectModelOnly {
            direct_only_tool_names.push(executor.tool_name().to_string());
            continue;
        }

        if exposure == ToolExposure::Hidden {
            continue;
        }

        let mut spec = executor.spec().clone();
        if let Some(schema) = executor.effective_input_schema() {
            canonical_input_schemas.insert(executor.tool_name().clone(), schema.clone());
        }
        effective_contract_revisions.insert(
            executor.tool_name().clone(),
            executor.effective_contract_revision().to_owned(),
        );
        has_nested_apply_patch |= executor.tool_name() == &ToolName::plain("apply_patch");
        if executor.tool_name() == &ToolName::plain("inspect_files") {
            let routes = executor.runtime().operation_routes();
            has_nested_list_files |= routes.contains_key("list");
            has_nested_file_search |= routes.get("search") == Some(&ToolName::plain("file_search"));
        }
        if executor.authorization_class() != TypedToolClass::DynamicExternal
            && executor.tool_name().name == "read_file"
            && let ToolSpec::Function(tool) = &mut spec
            && let Some(properties) = &mut tool.parameters.properties
        {
            properties.remove("force_fresh");
            if let Some(properties) = canonical_input_schemas
                .get_mut(executor.tool_name())
                .and_then(|schema| schema.get_mut("properties"))
                .and_then(serde_json::Value::as_object_mut)
            {
                properties.remove("force_fresh");
            }
        }

        if exposure == ToolExposure::Deferred {
            deferred_code_mode_nested_tool_specs.push(spec);
        } else {
            // Keep frequently used built-in contracts eager to avoid discovery
            // round trips for execution, recovery, editing, and planning. MCP,
            // plugin, extension, and other dynamic-external tools remain discoverable at runtime but
            // keep their schemas lazy to avoid rebuilding the prompt around
            // an external inventory that can change between turns.
            if executor.authorization_class() != TypedToolClass::DynamicExternal
                && matches!(
                    executor.tool_name().name.as_str(),
                    "exec_command"
                        | "apply_patch"
                        | "read_file"
                        | "read_tool_output"
                        | "update_plan"
                )
                && let Some(mut definition) = codex_tools::code_mode_tool_definition_for_spec(&spec)
            {
                // Detailed result contracts are available through resolve_tool.
                // Eager descriptions retain lifecycle/recovery semantics; do not
                // replay the large transport union on every model generation.
                // Command results get one compact named shape instead: with an
                // `unknown` result, cells reconstruct these fields every turn.
                definition.output_schema =
                    (definition.name == "exec_command")
                        .then(crate::tools::handlers::shell_spec::unified_exec_eager_output_schema);
                // Eager prompt projection only: registration and resolve_tool keep
                // the full contract, and the handlers still decode these fields.
                // Keep legacy and specialized fields off the eager surface; a rejected
                // update_plan names `superseded` and `scope_change_refs` when they apply.
                let withdrawn: &[&str] = match &*definition.name {
                    "read_file" => &[
                        "encoding",
                        "if_file_revision",
                        "resume_filter",
                        "revision",
                    ],
                    "read_tool_output" => &["audit_only", "cell_recovery", "source_thread_id"],
                    "exec_command" => &["login", "tty", "stall_timeout_ms"],
                    "update_plan" => &[
                        "inventory",
                        "measurements",
                        "report_blocked",
                        "scope_change_instructions",
                        "scope_change_refs",
                        "scope_change_reviewed_revision",
                        "superseded",
                    ],
                    _ => &[],
                };
                if let Some(schema) = definition
                    .input_schema
                    .as_mut()
                    .and_then(serde_json::Value::as_object_mut)
                {
                    if definition.name == "update_plan"
                        && let Some(checklist) = schema
                            .get_mut("oneOf")
                            .and_then(serde_json::Value::as_array_mut)
                            .and_then(|branches| {
                                branches.iter_mut().find(|branch| {
                                    branch.pointer("/properties/plan").is_some()
                                })
                            })
                            .and_then(serde_json::Value::as_object_mut)
                    {
                        // Advertise the ordinary checklist branch, not report_blocked.
                        *schema = std::mem::take(checklist);
                        // These constraints involve only deferred inventory and scope changes.
                        schema.remove("allOf");
                    }
                    if let Some(properties) = schema
                        .get_mut("properties")
                        .and_then(serde_json::Value::as_object_mut)
                    {
                        if matches!(&*definition.name, "read_file" | "read_tool_output") {
                            defer_nested_selector_details(properties);
                        }
                        for field in withdrawn {
                            properties.remove(*field);
                        }
                    }
                    // Argument alternatives (such as update_plan's action choices)
                    // declare their own properties. Omit any branch that requires a
                    // withdrawn field, but keep resolve's ordinary revision guard.
                    for combinator in ["oneOf", "anyOf"] {
                        let Some(branches) = schema
                            .get_mut(combinator)
                            .and_then(serde_json::Value::as_array_mut)
                        else {
                            continue;
                        };
                        branches.retain(|branch| {
                            !branch
                                .get("required")
                                .and_then(serde_json::Value::as_array)
                                .is_some_and(|required| {
                                    required.iter().any(|name| {
                                        name.as_str().is_some_and(|name| withdrawn.contains(&name))
                                    })
                                })
                        });
                        for branch in branches.iter_mut() {
                            if let Some(properties) = branch
                                .get_mut("properties")
                                .and_then(serde_json::Value::as_object_mut)
                            {
                                for field in withdrawn {
                                    properties.remove(*field);
                                }
                            }
                        }
                        if branches.is_empty() {
                            schema.remove(combinator);
                        }
                    }
                    if &*definition.name == "read_file" {
                        // `path` is the only advertised locator once its alias is withdrawn.
                        schema.remove("oneOf");
                        schema.insert("required".to_string(), serde_json::json!(["path"]));
                    }
                    if &*definition.name == "read_tool_output" {
                        // Selectors are the only advertised mode once audit_only is withdrawn.
                        schema.remove("oneOf");
                        schema.insert(
                            "required".to_string(),
                            serde_json::json!(["artifact_id", "selectors"]),
                        );
                    }
                }
                // A field's first sentence states its purpose; every request repeats it.
                for schema in [&mut definition.input_schema, &mut definition.output_schema] {
                    if let Some(schema) = schema.as_mut() {
                        keep_first_description_sentences(schema);
                    }
                }
                if definition.name == "apply_patch" {
                    definition.description = codex_prompts::APPLY_PATCH_EAGER_INSTRUCTIONS.trim_end().into();
                } else if definition.name == "exec_command" {
                    definition.description = crate::tools::handlers::shell_spec::eager_exec_command_description(
                        definition.description.contains("Windows safety rules"),
                    )
                    .into();
                } else if definition.name == "read_tool_output" {
                    definition.description =
                        crate::tools::handlers::read_tool_output_spec::EAGER_READ_TOOL_OUTPUT_DESCRIPTION.into();
                } else if definition.name == "read_file" {
                    definition.description =
                        crate::tools::handlers::read_file::eager_read_file_description().into();
                } else if definition.name == "update_plan" {
                    definition.description = "Update a progress checklist or pin task requirements. Choose one action: set for status changes, plan to replace rows, nonempty pin to add requirements, or inventory. At most one step may be in_progress. Combine final status changes and resolve with the current expected_revision. For stored rows needing no change, send only nonempty resolve and exact current expected_revision. Checklist statuses are not proof of task correctness. Use the latest update receipt and retained plan context for revision, step_ids and unresolved obligations. A blocker receipt gives blocked_prerequisite.plan_revision, not the full checklist. For an ordinary inventory:<id> obligation without a bound proof, send inventory separately from checklist actions and resolve, using the current expected_revision and inventory: {dispositions: [{id: \"inventory:<id>\", status: \"verified\", evidence: \"<reference or concrete rationale>\"}]} (no_defect also closes; not_applicable, blocked and unverified leave it open). For registering inventory, native or worker proof, report_blocked, measurements, or scope changes, use resolve_tool(\"update_plan\").description.".into();
                }
                if read_task_eager_only
                    && !matches!(&*definition.name, "read_file" | "read_tool_output")
                {
                    // Advertise the name, not the full eager contract. Keep
                    // registration and authoritative deferred resolution unchanged.
                    lazy_builtin_tool_names.push(definition.name.to_string());
                } else {
                    eager_nested_tool_definitions.push(definition);
                }
            } else if executor.authorization_class() != TypedToolClass::DynamicExternal
                && executor.tool_name().namespace.is_none()
            {
                // Callable, but otherwise named nowhere the model can see.
                lazy_builtin_tool_names.push(executor.tool_name().name.clone());
            }
            code_mode_nested_tool_specs.push(spec);
        }
    }

    phases.mark("code_mode_specs");
    direct_only_tool_names.sort();
    direct_only_tool_names.dedup();
    let mut eager_nested_tool_descriptions = if eager_nested_tool_definitions.is_empty() {
        Vec::new()
    } else {
        vec![codex_code_mode::render_code_mode_tool_bundle(
            &eager_nested_tool_definitions,
        )]
    };
    if !has_nested_apply_patch {
        eager_nested_tool_descriptions.push("Nested apply_patch is unavailable in this session.".to_string());
    }
    if has_nested_list_files && !read_task_eager_only {
        eager_nested_tool_descriptions.push(
            r#"- `await tools.inspect_files({operation:"list", arguments:{path, include?, exclude?, exclude_directories?, include_hidden?, include_ignored?, include_metadata?, summary_only?, max_depth?, max_entries?}})`: include/exclude/exclude_directories are arrays of case-sensitive basename patterns, never booleans. Default depth 8 and 2000 entries; respects .gitignore inside Git repositories and skips hidden directories unless include_ignored/include_hidden. Returns `{entries:[{path,kind}], truncated, complete}`; check completeness and per-path errors. summary_only:true aggregates counts and bytes. For root-relative patterns and other options, resolve_tool("inspect_files") gives the full contract."#.to_string(),
        );
    }
    // Derive availability from the same admitted group used by resolve_tool,
    // not installation layout, PATH or a sibling inspect_files operation.
    eager_nested_tool_descriptions.push(if has_nested_file_search {
        r#"- `await search_files(pattern, {path?, glob?, fixed?, ignore_case?, lines?, max_per_file?, count_only?, hydrate?, enclosing?, context_lines?, preferred_paths?, page_size?, cursor?, hidden?, no_ignore?})`: uses the admitted `inspect_files/search` operation (trusted bundled ripgrep). Returns `{files:[{path,count,lines?,source?,hydration?}],match_count,complete,errors?,hint?}`. `match_count` counts matching lines, not occurrences. With `count_only:true`, read `match_count` and `file_count` instead of `files`; do not request lines, hydration or pagination. A string pattern is a regex unless `fixed:true`; an array of 1–64 literals shares one scan. Preferred result paths request hydration unless explicitly disabled or counting only. For paged results, choose page_size: 1–1000 once; pass the returned continuation as cursor with the same pattern and filters. Counts are page-local; use `pagination.totals` for search totals when available. Check complete and coverage before treating a miss as absence. Line previews can still be truncated; check delivery and recover needed source spans. With enclosing, `files[].enclosures` groups resolved byte spans by hit lines; `context_only_lines` marks verified module-level misses with line context. Native selector errors remain visible."#.to_owned()
    } else {
        "Native file search is unavailable. Use read_file search selectors for known files.".to_owned()
    });
    if !lazy_builtin_tool_names.is_empty() {
        // Names only: built-ins keep this line stable when external inventories change.
        lazy_builtin_tool_names.sort();
        lazy_builtin_tool_names.dedup();
        eager_nested_tool_descriptions.push(format!(
            "Other built-in nested tools (lazy contracts; resolve_tool(name) and call in the same cell): {}.",
            lazy_builtin_tool_names
                .iter()
                .map(|name| match name.as_str() {
                    "manage_process" => "manage_process (interact with one owned process or wait for a group)",
                    name => name,
                })
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let has_nested_exec_command = code_mode_nested_tool_specs
        .iter()
        .chain(&deferred_code_mode_nested_tool_specs)
        .any(|spec| matches!(spec, ToolSpec::Function(tool) if tool.name == "exec_command"));
    let mut code_mode_tool = create_code_mode_tool(
        has_nested_exec_command,
        &direct_only_tool_names,
        &eager_nested_tool_descriptions,
    );
    if matches!(turn_context.session_source, SessionSource::SubAgent(_))
        && let ToolSpec::Freeform(tool) = &mut code_mode_tool
    {
        tool.description.insert_str(0, "Worker capabilities: use native read/search to independently confirm findings. Worker commands and owned process tools follow inherited permissions and validation policy. Commands are not confined to the assignment's write scope, and read-only assignments must stay read-only. External tools remain unavailable. Scoped apply_patch requires a typed writable assignment. Root-owned integration/delegation/acceptance restrictions remain in force. If permitted tools cannot finish the assignment, preserve useful results and report the exact blocked/unverified remainder; a blocked operation is not completion.\n\n");
    }
    phases.mark("exec_description");
    let mut result: Vec<Arc<dyn CoreToolRuntime>> = vec![Arc::new(CodeModeExecuteHandler::new_with_input_schemas(
        code_mode_tool,
        code_mode_nested_tool_specs,
        deferred_code_mode_nested_tool_specs,
        canonical_input_schemas,
        effective_contract_revisions,
        executors,
    ))];
    phases.mark("nested_catalog");
    result.push(Arc::new(CodeModeWaitHandler));
    Ok(result)
}

/// Keep the concrete forms used for ordinary reads and recovery in the eager
/// Code Mode contract. The original spec is registered unchanged for dispatch
/// and its named arguments section remains available on demand.
fn defer_nested_selector_details(properties: &mut serde_json::Map<String, serde_json::Value>) {
    let Some(variants) = properties.get_mut("selectors")
        .and_then(|s| s.get_mut("items"))
        .and_then(|s| s.get_mut("oneOf"))
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    let mut deferred = Vec::new();
    variants.retain(|variant| {
        let Some(kind) = variant.pointer("/properties/kind/enum/0").and_then(serde_json::Value::as_str) else {
            return true;
        };
        if matches!(kind, "structured" | "json_pointer" | "section" | "enclosing" | "tail") {
            deferred.push(kind.to_owned());
            false
        } else {
            true
        }
    });
    if !deferred.is_empty() {
        // A kind-only branch names each available selector without repeating
        // its specialized input schema. It is not an execution validator.
        variants.push(serde_json::json!({
            "type": "object",
            "properties": {"kind": {"type": "string", "enum": deferred}},
            "required": ["kind"],
            "additionalProperties": true,
            "description": "Use resolve_tool(name).section(\"structured\") or .section(\"json_pointer\") for those selectors; other forms are in section(\"arguments\")."
        }));
    }
}

/// Reduces every field description in an eager schema to its first sentence, in place.
fn keep_first_description_sentences(schema: &mut serde_json::Value) {
    match schema {
        serde_json::Value::Object(object) => {
            for (key, value) in object.iter_mut() {
                match value {
                    serde_json::Value::String(text) if key == "description" => {
                        let kept = codex_code_mode::first_sentence(text).len();
                        text.truncate(kept);
                    }
                    _ => keep_first_description_sentences(value),
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                keep_first_description_sentences(item);
            }
        }
        _ => {}
    }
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
fn add_tool_sources(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) -> Result<(), String> {
    // Build the benchmark catalog from scratch, before Code Mode records
    // nested capabilities. No shell, process aliases, edits, agents, plugins,
    // recovery readers, or caller-supplied tools enter this registry.
    if codex_sandboxing::retrieval_fixture().is_some() {
        planned_tools.add_with_authorization_class(ReadFileHandler, TypedToolClass::ReadSearch);
        planned_tools.add_with_authorization_class(ListFilesHandler, TypedToolClass::ReadSearch);
        crate::tools::handlers::FileSearchHandler::bundled_rg()
            .map_err(|e| format!("retrieval fixture requires trusted bundled ripgrep: {e}"))?;
        planned_tools.add_with_authorization_class(
            crate::tools::handlers::FileSearchHandler, TypedToolClass::ReadSearch,
        );
        return crate::tools::handlers::native_tools::consolidate_native_tools(
            &mut planned_tools.runtimes, search_tool_enabled(context.step_context.turn.as_ref()),
        );
    }
    add_unified_exec_tools(context, planned_tools);
    if !cfg!(windows) {
        for runtime in &mut planned_tools.runtimes {
            crate::tools::handlers::shell_spec::omit_windows_shell_guidance(runtime.spec_mut());
        }
    }
    add_mcp_resource_tools(context, planned_tools);
    add_core_utility_tools(context, planned_tools);
    add_collaboration_tools(context, planned_tools);
    // Only operations available under the worker's authority enter its groups.
    restrict_worker_tool_exposure(
        context.step_context.turn.as_ref(),
        &mut planned_tools.runtimes,
        context.exposure_identity.worker_patch_exposed,
    );
    crate::tools::handlers::native_tools::consolidate_native_tools(
        &mut planned_tools.runtimes,
        search_tool_enabled(context.step_context.turn.as_ref()),
    )?;
    add_mcp_runtime_tools(context, planned_tools);
    add_extension_tools(context, planned_tools);
    add_dynamic_tools(context, planned_tools);
    Ok(())
}

/// The current approval policy determines whether command approval hints are advertised.
pub(crate) fn shell_approval_surface(turn_context: &TurnContext) -> bool {
    allows_inline_sandbox_approval(turn_context.approval_policy.value())
}

#[instrument(level = "trace", skip_all)]
fn add_unified_exec_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    let turn_context = context.step_context.turn.as_ref();
    if context.step_context.environments.primary().is_none() {
        return;
    }

    let allow_escalated_sandbox_permissions = shell_approval_surface(turn_context);
    planned_tools.add_with_authorization_class(
        ExecCommandHandler::new(ExecCommandHandlerOptions {
            allow_login_shell: turn_context.config.permissions.allow_login_shell,
            allow_escalated_sandbox_permissions,
        }),
        TypedToolClass::Shell,
    );
    planned_tools.add_with_exposure_and_authorization_class(
        CargoWorkspaceHandler,
        if search_tool_enabled(turn_context) {
            ToolExposure::Deferred
        } else {
            ToolExposure::Direct
        },
        TypedToolClass::Shell,
    );
    let terminal_timeout = turn_context.config.background_terminal_max_timeout;
    planned_tools.add_with_authorization_class(
        WriteStdinHandler::new(terminal_timeout),
        TypedToolClass::Shell,
    );
    planned_tools.add_with_authorization_class(
        crate::tools::handlers::WaitProcessesHandler::new(terminal_timeout),
        TypedToolClass::Shell,
    );
}

#[instrument(level = "trace", skip_all)]
fn add_mcp_resource_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    if context.mcp_tools.is_some() && context.exposure_identity.mcp_resources_available {
        let exposure = if search_tool_enabled(context.step_context.turn.as_ref()) {
            ToolExposure::Deferred
        } else {
            ToolExposure::Direct
        };
        planned_tools.add_with_exposure_and_authorization_class(
            ListMcpResourcesHandler,
            exposure,
            TypedToolClass::DynamicExternal,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            ReadMcpResourceHandler,
            exposure,
            TypedToolClass::DynamicExternal,
        );
    }
}

#[instrument(level = "trace", skip_all)]
fn add_core_utility_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    let turn_context = context.step_context.turn.as_ref();
    let environments = &context.step_context.environments;
    let local_ready = environments.primary().is_some();
    planned_tools.add_with_authorization_class(ReadToolOutputHandler, TypedToolClass::ReadSearch);
    planned_tools.add_with_exposure_and_authorization_class(
        CompareArtifactsHandler,
        if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
        TypedToolClass::ReadSearch,
    );
    planned_tools.add_with_exposure_and_authorization_class(
        LineMapHandler,
        if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
        TypedToolClass::ReadSearch,
    );
    // Host skill locators remain readable even when no execution environment exists.
    // The handler still requires an environment for ordinary filesystem paths.
    planned_tools.add_with_authorization_class(ReadFileHandler, TypedToolClass::ReadSearch);
    if local_ready || environments.starting().is_some() {
        planned_tools.add_with_exposure_and_authorization_class(
            LookupExecutableHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::BackendCapabilitiesHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            CanonicalPathsHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::StructuredQueryHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            ChecksumFileHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            LineEndingDiagnosticsHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::CheckSnapshotFreshnessHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_authorization_class(
            crate::tools::handlers::ReadStatusHandler,
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::WaitForFileHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
    }
    if local_ready {
        planned_tools.add_with_authorization_class(ListFilesHandler, TypedToolClass::ReadSearch);
        // Native Git tools require full disk read access.
        if turn_context
            .file_system_sandbox_policy()
            .has_full_disk_read_access()
        {
            if crate::tools::handlers::FileSearchHandler::bundled_rg().is_ok() {
                planned_tools.add_with_authorization_class(
                    crate::tools::handlers::FileSearchHandler,
                    TypedToolClass::ReadSearch,
                );
            }
            planned_tools.add_with_exposure_and_authorization_class(
                crate::tools::handlers::GitInspectionHandler,
                if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
                TypedToolClass::ReadSearch,
            );
            planned_tools.add_with_exposure_and_authorization_class(
                crate::tools::handlers::GitStatusHandler,
                if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
                TypedToolClass::ReadSearch,
            );
            planned_tools.add_with_exposure_and_authorization_class(
                crate::tools::handlers::GitConflictsHandler,
                if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
                TypedToolClass::ReadSearch,
            );
            planned_tools.add_with_exposure_and_authorization_class(
                ClassifyPathsHandler,
                if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
                TypedToolClass::ReadSearch,
            );
            planned_tools.add_with_exposure_and_authorization_class(
                GitBlameHandler,
                if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
                TypedToolClass::ReadSearch,
            );
            // Host-side readers, gated like Git: they read local files or
            // processes directly rather than through the environment.
            if cfg!(windows) {
                planned_tools.add_with_exposure_and_authorization_class(
                    crate::tools::handlers::ListProcessesHandler,
                    if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
                    TypedToolClass::ReadSearch,
                );
            }
        }
        planned_tools.add_with_authorization_class(
            crate::tools::handlers::SaveTurnDiffHandler,
            TypedToolClass::StructuredEdit,
        );
    }

    planned_tools.add_with_authorization_class(
        PlanHandler,
        TypedToolClass::OwnTask,
    );

    if environments.starting().is_some() {
        planned_tools.add_with_authorization_class(
            WaitForEnvironmentHandler,
            TypedToolClass::CodeModeControl,
        );
    }

    if context.exposure_identity.request_user_input_eligible {
        planned_tools.add_with_exposure_and_authorization_class(
            RequestUserInputHandler,
            ToolExposure::DirectModelOnly,
            TypedToolClass::OwnTask,
        );
    }

    // KD4 has no sandbox: commands and file tools already run with full access,
    // so the legacy `request_permissions` tool is not offered.

    let plugin_install_exposure = if search_tool_enabled(turn_context) {
        ToolExposure::Deferred
    } else {
        ToolExposure::Direct
    };
    if let Some(candidates) = context
            .tool_suggest_candidates
            .filter(|candidates| !candidates.tools.is_empty())
    {
        if candidates.presentation == crate::tools::router::ToolSuggestPresentation::ListTool {
            planned_tools.add_with_exposure_and_authorization_class(
                ListAvailablePluginsToInstallHandler::new(collect_request_plugin_install_entries(
                    &candidates.tools,
                )),
                plugin_install_exposure,
                TypedToolClass::ReadSearch,
            );
        }
        planned_tools.add_with_exposure_and_authorization_class(
            RequestPluginInstallHandler::new(candidates.tools.clone(), candidates.presentation),
            plugin_install_exposure,
            TypedToolClass::DynamicExternal,
        );
    } else if context.tool_suggest_candidates.is_none() {
        planned_tools.add_with_exposure_and_authorization_class(
            ListAvailablePluginsToInstallHandler::on_demand(),
            plugin_install_exposure,
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            RequestPluginInstallHandler::on_demand(),
            plugin_install_exposure,
            TypedToolClass::DynamicExternal,
        );
    }

    // The sole native patch entrypoint is runtime-owned, not catalog-selected.
    if local_ready {
        planned_tools.add_with_authorization_class(
            ApplyPatchHandler,
            TypedToolClass::StructuredEdit,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::workspace::WorkspaceHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::StructuredEdit,
        );
    }


    if local_ready
        && turn_context
            .model_info
            .input_modalities
            .contains(&InputModality::Image)
    {
        planned_tools.add_with_authorization_class(
            ViewImageHandler::new(ViewImageToolOptions {
                can_request_original_image_detail: can_request_original_image_detail(
                    &turn_context.model_info,
                ),
            }),
            TypedToolClass::ReadSearch,
        );
    }
}

#[instrument(level = "trace", skip_all)]
fn add_collaboration_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    let turn_context = context.step_context.turn.as_ref();
    let can_spawn = !turn_context.session_source.is_non_root_agent()
        && context.step_context.environments.primary().is_some();
    let agent_surface_stage = context.exposure_identity.agent_surface_stage;
    if agent_surface_stage != AgentSurfaceStage::Prohibited {
        // Agent coordination is a core-owned top-level control: the model
        // spawns, messages and waits for agents directly, never from a cell.
        let exposure = ToolExposure::DirectModelOnly;
        let tool_namespace = active_collaboration_namespace(turn_context, agent_surface_stage);
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(AgentLockHandler, tool_namespace),
            exposure,
            TypedToolClass::AgentCommunication,
        );
        if can_spawn {
            planned_tools.add_arc_with_exposure_and_authorization_class(
                multi_agent_v2_handler(
                    SpawnAgentHandlerV2::new(SpawnAgentToolOptions {
                        hide_agent_metadata: turn_context
                            .config
                            .multi_agent_v2
                            .hide_spawn_agent_metadata,
                        usage_hint_text: turn_context
                            .config
                            .multi_agent_v2
                            .usage_hint_text
                            .clone(),
                    }),
                    tool_namespace,
                ),
                exposure,
                TypedToolClass::RootTaskControl,
            );
        }
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(SendMessageHandlerV2, tool_namespace),
            exposure,
            TypedToolClass::AgentCommunication,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(FollowupTaskHandlerV2, tool_namespace),
            exposure,
            TypedToolClass::RootTaskControl,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(
                WaitAgentHandlerV2::new(context.wait_agent_timeouts),
                tool_namespace,
            ),
            exposure,
            TypedToolClass::AgentCommunication,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(InterruptAgentHandler, tool_namespace),
            exposure,
            TypedToolClass::RootTaskControl,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(ListAgentsHandlerV2, tool_namespace),
            exposure,
            TypedToolClass::AgentCommunication,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(DeclareEditIntentsHandler, tool_namespace),
            exposure,
            TypedToolClass::OwnTask,
        );
        if agent_surface_stage != AgentSurfaceStage::TypedAdministration {
            return;
        }
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(GetAgentTaskHandler, tool_namespace),
            exposure,
            TypedToolClass::OwnTask,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(GetAgentPartialResultHandler, tool_namespace),
            exposure,
            TypedToolClass::OwnTask,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(GroupAgentFindingsHandler, tool_namespace),
            exposure,
            TypedToolClass::OwnTask,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(SetAgentGateHandler, tool_namespace),
            exposure,
            TypedToolClass::OwnTask,
        );
        if turn_context.session_source.is_non_root_agent() {
            planned_tools.add_arc_with_exposure_and_authorization_class(
                multi_agent_v2_handler(PublishAgentPartialResultHandler, tool_namespace),
                exposure,
                TypedToolClass::OwnTask,
            );
            planned_tools.add_arc_with_exposure_and_authorization_class(
                multi_agent_v2_handler(SubmitAgentReceiptHandler, tool_namespace),
                exposure,
                TypedToolClass::OwnTask,
            );
        }
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(AmendAgentTaskHandler, tool_namespace),
            exposure,
            TypedToolClass::RootTaskControl,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(WaiveAgentGateHandler, tool_namespace),
            exposure,
            TypedToolClass::RootTaskControl,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(AbandonAgentTaskHandler, tool_namespace),
            exposure,
            TypedToolClass::RootTaskControl,
        );
    }
}

#[instrument(
    level = "trace",
    skip_all,
    fields(
        direct_mcp_tool_count = context.mcp_tools.map_or(0, <[ToolInfo]>::len),
        deferred_mcp_tool_count = context.deferred_mcp_tools.map_or(0, <[ToolInfo]>::len)
    )
)]
fn add_mcp_runtime_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    let authority = |tool: &codex_mcp::ToolInfo| {
        // Share the exact provider inputs used by remembered approvals. Do not
        // expose its raw provider values in the model-visible revision.
        let inputs = context
            .step_context
            .mcp
            .manager()
            .approval_authority(&tool.server_name);
        let canonical = codex_config::schema::canonicalize(&serde_json::json!({
            "provider": inputs,
            "server": tool.server_name,
            "origin": "stdio",
            "connector": null,
            "annotations": tool.tool.annotations,
        }));
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(canonical.to_string().as_bytes()))
    };
    if let Some(mcp_tools) = context.mcp_tools {
        for tool in mcp_tools {
            match McpHandler::new(tool.clone()) {
                Ok(handler) => {
                    planned_tools.add_mcp_runtime(handler, ToolExposure::Direct, authority(tool))
                }
                Err(err) => planned_tools.reject_tool(&tool.canonical_tool_name(), &err),
            }
        }
    }

    if let Some(deferred_mcp_tools) = context.deferred_mcp_tools {
        for tool in deferred_mcp_tools {
            // Deferred exposure also defers compiling the input contract to the
            // tool's first call; admission limits are still enforced here.
            match McpHandler::deferred(tool.clone()) {
                Ok(handler) => {
                    planned_tools.add_mcp_runtime(handler, ToolExposure::Deferred, authority(tool))
                }
                Err(err) => planned_tools.reject_tool(&tool.canonical_tool_name(), &err),
            }
        }
    }
}

#[instrument(
    level = "trace",
    skip_all,
    fields(dynamic_tool_count = context.dynamic_tools.len())
)]
fn add_dynamic_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    for spec in context.dynamic_tools {
        match spec {
            DynamicToolSpec::Function(tool) => {
                let handler = match DynamicToolHandler::new(tool) {
                    Ok(handler) => handler,
                    Err(err) => {
                        planned_tools.reject_tool(&ToolName::plain(&tool.name), &err);
                        continue;
                    }
                };
                planned_tools
                    .add_with_authorization_class(handler, TypedToolClass::DynamicExternal);
            }
            DynamicToolSpec::Namespace(namespace) => {
                for tool in &namespace.tools {
                    let DynamicToolNamespaceTool::Function(tool) = tool;
                    let handler = match DynamicToolHandler::new_in_namespace(namespace, tool) {
                        Ok(handler) => handler,
                        Err(err) => {
                            planned_tools.reject_tool(
                                &ToolName::namespaced(&namespace.name, &tool.name),
                                &err,
                            );
                            continue;
                        }
                    };
                    planned_tools
                        .add_with_authorization_class(handler, TypedToolClass::DynamicExternal);
                }
            }
        }
    }
}

#[instrument(
    level = "trace",
    skip_all,
    fields(extension_tool_executor_count = context.extension_tool_executors.len())
)]
fn add_extension_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    // Extension ToolContributor implementations are resolved into executors
    // before planning. Core only adapts those executors into its runtime set.
    append_extension_tool_executors(
        context.step_context.turn.as_ref(),
        context.extension_tool_executors,
        planned_tools,
    );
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

fn prepend_code_mode_executors(
    context: &CoreToolPlanContext<'_>,
    planned_tools: &mut PlannedTools,
) -> Result<(), String> {
    let turn_context = context.step_context.turn.as_ref();
    let code_mode_executors = build_code_mode_executors(
        turn_context,
        context.exposure_identity.scoped_read_only_assignment,
        planned_tools.runtimes(),
    )?;
    // `exec` and `wait` are the model's entry to every ordinary tool, so they
    // are core-owned top-level controls rather than nested tools.
    planned_tools.runtimes.splice(
        0..0,
        code_mode_executors.into_iter().map(|runtime| {
            RegisteredTool::with_exposure(
                runtime,
                ToolExposure::DirectModelOnly,
                TypedToolClass::CodeModeControl,
            )
        }),
    );
    Ok(())
}

fn append_extension_tool_executors(
    turn_context: &TurnContext,
    executors: &[Arc<dyn ToolExecutor<ExtensionToolCall>>],
    planned_tools: &mut PlannedTools,
) {
    if executors.is_empty() {
        return;
    }

    for executor in executors.iter().cloned() {
        let tool_name = executor.tool_name();
        if tool_name == ToolName::namespaced(IMAGE_GEN_NAMESPACE, IMAGEGEN_TOOL_NAME)
            && !standalone_image_generation_model_visible(turn_context)
        {
            continue;
        }
        let spec = executor.spec();
        let Some(spec_tool_name) = spec.sole_callable_tool_name() else {
            let warning = format!(
                "Tool `{tool_name}` was not loaded because its specification must declare exactly one callable tool."
            );
            warn!("{warning}");
            planned_tools.warnings.push(warning);
            continue;
        };
        if spec_tool_name != tool_name {
            let warning = format!(
                "Tool `{tool_name}` was not loaded because its specification declares `{spec_tool_name}`."
            );
            warn!("{warning}");
            planned_tools.warnings.push(warning);
            continue;
        }
        // Top-level model tools are a fixed core-owned set; an extension
        // cannot add one. Its tools run only inside Code Mode.
        if executor.exposure() == ToolExposure::DirectModelOnly {
            planned_tools.reject_tool(
                &tool_name,
                &"extension tools run only inside Code Mode `exec` and cannot be top-level model tools",
            );
            continue;
        }
        planned_tools.add_with_authorization_class(
            ExtensionToolAdapter::with_registered_spec(executor, spec),
            TypedToolClass::DynamicExternal,
        );
    }
}

fn multi_agent_v2_handler(
    handler: impl CoreToolRuntime + 'static,
    namespace: Option<&str>,
) -> Arc<dyn CoreToolRuntime> {
    match namespace {
        Some(namespace) => Arc::new(MultiAgentV2NamespaceOverride {
            handler: Arc::new(handler),
            namespace: namespace.to_string(),
        }),
        None => Arc::new(handler),
    }
}

struct MultiAgentV2NamespaceOverride {
    handler: Arc<dyn CoreToolRuntime>,
    namespace: String,
}

impl ToolExecutor<ToolInvocation> for MultiAgentV2NamespaceOverride {
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(self.namespace.clone(), self.handler.tool_name().name)
    }

    fn spec(&self) -> ToolSpec {
        match self.handler.spec() {
            ToolSpec::Function(tool) => ToolSpec::Namespace(ResponsesApiNamespace {
                name: self.namespace.clone(),
                description: MULTI_AGENT_V2_NAMESPACE_DESCRIPTION.to_string(),
                tools: vec![ResponsesApiNamespaceTool::Function(tool)],
            }),
            spec => spec,
        }
    }

    fn exposure(&self) -> ToolExposure {
        self.handler.exposure()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        self.handler.supports_parallel_tool_calls()
    }

    fn search_info_for_registered_spec(
        &self,
        registered_spec: &ToolSpec,
    ) -> Option<ToolSearchInfo> {
        self.handler
            .search_info_for_registered_spec(registered_spec)
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        self.handler.handle(invocation)
    }
}

impl CoreToolRuntime for MultiAgentV2NamespaceOverride {
    fn terminal_failure_reuse(&self) -> crate::tools::registry::TerminalFailureReuse {
        self.handler.terminal_failure_reuse()
    }

    // The namespace changes only the model-facing name. Classification and
    // hook matching keep the wrapped handler's identity.
    fn semantic_tool_name(&self) -> ToolName {
        self.handler.semantic_tool_name()
    }

    fn pre_tool_use_hook_name(
        &self,
        _tool_name: &ToolName,
        payload: &crate::tools::context::ToolPayload,
    ) -> Option<crate::tools::hook_names::HookToolName> {
        self.handler
            .pre_tool_use_hook_name(&self.handler.tool_name(), payload)
    }

    fn post_tool_use_hook_name(
        &self,
        invocation: &ToolInvocation,
    ) -> Option<crate::tools::hook_names::HookToolName> {
        self.handler.post_tool_use_hook_name(&ToolInvocation {
            tool_name: self.handler.tool_name(),
            ..invocation.clone()
        })
    }

    fn delegates_workspace_admission(&self) -> bool {
        self.handler.delegates_workspace_admission()
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        self.handler.waits_for_runtime_cancellation()
    }

    fn cancellation_requires_commit_barrier(&self) -> bool {
        self.handler.cancellation_requires_commit_barrier()
    }

    fn matches_kind(&self, payload: &crate::tools::context::ToolPayload) -> bool {
        self.handler.matches_kind(payload)
    }
}

