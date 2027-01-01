//! Routing a resolved call to the registry.

mod assignment_authorization;
mod extension_surface;
mod manifest;
mod model_call;
mod planning_identity;

use crate::FunctionCallError;
use crate::agent::task_capabilities::CapabilityRefusals;
use crate::agent::task_capabilities::TypedToolClass;
use crate::client_common::ToolSchemaArtifact;
use crate::context::ApprovalPromptContext;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::exposure::ToolExposureIdentity;
use crate::tools::handlers::ToolSearchHandlerCache;
use crate::tools::registry::AnyToolResult;
use crate::tools::registry::ToolRegistry;
use crate::tools::spec_plan::build_tool_router;
use crate::tools::tool_dispatch_trace::record_authorization_state_coordination;
use codex_mcp::ToolInfo;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_tools::ToolCall as ExtensionToolCall;
use codex_tools::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::instrument;

use manifest::ToolManifestCache;
pub use crate::tools::context::ToolCallSource;
pub use model_call::ToolCall;
pub(crate) use extension_surface::extension_tool_surface_revision;
pub(crate) use extension_surface::extension_tool_surface_snapshot;
pub(crate) use model_call::ToolCallBuildError;
pub(super) use assignment_authorization::authorize_bound_typed_tool_call;
use planning_identity::ResolvedToolPlanningIdentity;

/// A public registration already resolved to its trusted execution owner.
pub(crate) struct ResolvedToolCall {
    call: ToolCall,
    deferred_name: Option<ToolName>,
}

impl ResolvedToolCall {
    pub(crate) fn call(&self) -> &ToolCall {
        &self.call
    }

    pub(crate) fn into_parts(self) -> (ToolCall, Option<ToolName>) {
        (self.call, self.deferred_name)
    }
}

// Advisory only: schemas carry executable contracts and must not be silently cut.
const TOOL_SCHEMA_WARNING_BYTES: usize = 128 * 1024;

fn tool_schema_size_warning(schemas: &ToolSchemaArtifact) -> Option<String> {
    let bytes = schemas.serialized().len();
    (bytes > TOOL_SCHEMA_WARNING_BYTES).then(|| format!(
        "The model-visible tool schemas use {bytes} bytes (advisory budget: {TOOL_SCHEMA_WARNING_BYTES}). Turn off MCP servers, apps or plugins that you do not use to make every request smaller."
    ))
}

pub struct ToolRouter {
    registry: ToolRegistry,
    planning_warnings: Vec<String>,
    exposure_identity: ToolExposureIdentity,
    resolved_planning_identity: Option<ResolvedToolPlanningIdentity>,
    pub(crate) tool_search_sources: String,
    tool_search_handler: Option<Arc<super::handlers::ToolSearchHandler>>,
    manifest_cache: Mutex<ToolManifestCache>,
    deferred_tool_capability_revisions: OnceLock<Arc<HashMap<ToolName, String>>>,
}

pub(crate) struct ToolRouterParams<'a> {
    pub(crate) mcp_tools: Option<Vec<ToolInfo>>,
    pub(crate) deferred_mcp_tools: Option<Vec<ToolInfo>>,
    pub(crate) extension_tool_executors: Vec<Arc<dyn ToolExecutor<ExtensionToolCall>>>,
    pub(crate) dynamic_tools: &'a [DynamicToolSpec],
    pub(crate) exposure_identity: ToolExposureIdentity,
}

/// Completes an admitted dispatch even when router-side validation returns
/// before the registry can transfer terminal ownership to a handler.
struct ToolDispatchCompletionGuard(Arc<ToolDispatchState>);

impl Drop for ToolDispatchCompletionGuard {
    fn drop(&mut self) {
        // A panic is not a validation return. Leave the election to the
        // dispatch owner that joins the panic and records its failed trace.
        if !std::thread::panicking() {
            let _ = self.0.try_complete();
        }
    }
}

impl ToolRouter {

    pub(crate) fn try_from_context(
        step_context: &StepContext,
        params: ToolRouterParams<'_>,
        tool_search_handler_cache: &ToolSearchHandlerCache,
    ) -> Result<Self, String> {
        build_tool_router(step_context, params, tool_search_handler_cache)
    }




    pub(crate) fn from_parts_with_prepared_search_sources(
        mut registry: ToolRegistry,
        model_visible_specs: Vec<ToolSpec>,
        planning_warnings: Vec<String>,
        exposure_identity: ToolExposureIdentity,
        search: Option<(String, Arc<super::handlers::ToolSearchHandler>)>,
    ) -> Self {
        registry.set_model_visible_specs(model_visible_specs);
        let (search_sources, tool_search_handler) = match search {
            Some((sources, handler)) => (Some(sources), Some(handler)),
            None => (None, None),
        };
        let mut tool_search_sources = search_sources
            .unwrap_or_else(|| super::spec_plan::registered_search_sources(&registry, None));
        // Keep installed-but-rejected capabilities visible through the existing
        // source notice even when no callable survived registration.
        for warning in planning_warnings
            .iter()
            .filter(|warning| warning.starts_with(super::spec_plan::REJECTED_TOOL_WARNING_PREFIX))
        {
            if !tool_search_sources.is_empty() {
                tool_search_sources.push('\n');
            }
            tool_search_sources.push_str(warning);
        }
        let mut planning_warnings = planning_warnings;
        if let Some(warning) = tool_schema_size_warning(&registry.model_visible_schemas()) {
            tracing::warn!("{warning}");
            planning_warnings.push(warning);
        }
        Self {
            registry,
            planning_warnings,
            exposure_identity,
            resolved_planning_identity: None,
            tool_search_sources,
            tool_search_handler,
            manifest_cache: Mutex::new(ToolManifestCache::default()),
            deferred_tool_capability_revisions: OnceLock::new(),
        }
    }

    /// Exposure of the exact registered name, or `None` when nothing is
    /// registered under it. Model-origin admission accepts only
    /// `DirectModelOnly`; every other tool runs only inside Code Mode.
    pub(crate) fn tool_exposure(
        &self,
        name: &ToolName,
    ) -> Option<crate::tools::registry::ToolExposure> {
        self.registry.tool_exposure(name)
    }

    pub(crate) fn has_mcp_handler(&self, name: &ToolName) -> bool {
        use crate::tools::registry::ToolExposure;
        self.registry.registered_tool(name).is_some_and(|tool| {
            tool.provider_authority().is_some()
                && matches!(tool.exposure(), ToolExposure::Direct | ToolExposure::Deferred)
        })
    }

    pub(crate) fn native_name(&self, name: &ToolName) -> Option<&str> {
        self.registry.registered_tool(name)?.native_name()
    }

    /// The handler registered under this exact name, without its dispatch.
    pub(crate) fn registered_runtime(
        &self,
        name: &ToolName,
    ) -> Option<&Arc<dyn crate::tools::registry::CoreToolRuntime>> {
        Some(self.registry.registered_tool(name)?.runtime())
    }

    pub(crate) fn tool_search_sources(&self) -> &str {
        &self.tool_search_sources
    }

    /// Tools the deferred Desktop guidance names that this inventory, including
    /// deferred tools, lacks. Routers can be reused across turns, so the caller
    /// passes the current instructions rather than relying on the cache identity.
    pub(crate) fn desktop_guidance_unavailable_tools(&self, instructions: &str) -> String {
        let entries = self.registry.manifest_entries();
        let available = entries
            .iter()
            .map(|tool| tool.tool_name().name.as_str())
            .collect();
        crate::context::desktop_instructions::unavailable_tools(instructions, &available)
    }

    pub(crate) fn exposure_identity(&self) -> &ToolExposureIdentity {
        &self.exposure_identity
    }

    pub(crate) fn classify_tool_name(
        &self,
        tool_name: &ToolName,
    ) -> TypedToolClass {
        self.registry
            .tool_authorization_class(tool_name)
            .unwrap_or(TypedToolClass::Unknown)
    }

    pub(crate) fn planning_warnings(&self) -> &[String] {
        &self.planning_warnings
    }






    /// Resolve native operation groups before selecting authority, hooks,
    /// workspace evidence, scheduling or cancellation/process ownership.
    pub(crate) fn resolve_tool_call(&self, mut call: ToolCall) -> Result<ResolvedToolCall, FunctionCallError> {
        use crate::tools::registry::ToolExposure;
        let registered = self.registry.registered_tool(&call.tool_name)
            .filter(|tool| tool.exposure() != ToolExposure::Hidden)
            .ok_or_else(|| self.registry.unsupported_call(&call.tool_name, &call.payload))?;
        let deferred_name = (registered.exposure() == ToolExposure::Deferred)
            .then(|| call.tool_name.clone());
        if let Some(route) = registered.runtime().resolve_call(&call.payload)? {
            let target = self.registry.registered_tool(&route.name)
                .filter(|tool| tool.exposure() == ToolExposure::Hidden
                    && tool.authorization_class() == registered.authorization_class()
                    && Arc::ptr_eq(tool.runtime(), &route.runtime))
                .ok_or_else(|| FunctionCallError::RespondToModel(
                    "native operation is unavailable in this session".into(),
                ))?;
            call.tool_name = target.tool_name().clone();
            call.payload = route.payload;
        }
        Ok(ResolvedToolCall { call, deferred_name })
    }

    pub fn tool_supports_parallel(&self, call: &ToolCall) -> bool {
        self.registry
            .supports_parallel_tool_calls(&call.tool_name)
            .unwrap_or(false)
    }

    pub(crate) fn pre_tool_use_hook_may_run(
        &self,
        hooks: &codex_hooks::Hooks,
        call: &ToolCall,
    ) -> bool {
        self.registry
            .pre_tool_use_hook_may_run(hooks, &call.tool_name, &call.payload)
    }

    pub fn tool_waits_for_runtime_cancellation(&self, call: &ToolCall) -> bool {
        self.registry
            .waits_for_runtime_cancellation(&call.tool_name)
            .unwrap_or(false)
    }

    pub fn tool_owns_unified_exec_processes(&self, call: &ToolCall) -> bool {
        self.registry
            .owns_unified_exec_processes(&call.tool_name)
            .unwrap_or(false)
    }

    pub fn tool_cancellation_requires_commit_barrier(&self, call: &ToolCall) -> bool {
        self.registry
            .cancellation_requires_commit_barrier(&call.tool_name)
            .unwrap_or(false)
    }

    pub(crate) fn tool_cancellation_cleanup_deadline(
        &self,
        call: &ToolCall,
    ) -> std::time::Duration {
        self.registry.cancellation_cleanup_deadline(&call.tool_name)
    }

    pub(crate) fn reported_effects_action(&self, name: &ToolName, result: &serde_json::Value) -> Option<&'static str> {
        self.registry.reported_effects_action(name, result)
    }

    pub(crate) fn semantic_tool_name(&self, name: &ToolName) -> ToolName {
        self.registry.semantic_tool_name(name)
    }

    pub(crate) fn semantic_capabilities(
        &self,
        name: &ToolName,
    ) -> crate::tools::registry::ToolSemanticCapabilities {
        self.registry.semantic_capabilities(name)
    }

    pub(crate) fn terminal_failure_reuse(
        &self,
        name: &ToolName,
    ) -> crate::tools::registry::TerminalFailureReuse {
        self.registry.terminal_failure_reuse(name)
    }

    pub(crate) fn permits_shared_workspace_observation(&self, call: &ToolCall) -> bool {
        self.registry
            .permits_shared_workspace_observation(&call.tool_name, &call.payload)
    }

    pub(crate) fn only_observes(&self, call: &ToolCall) -> bool {
        self.registry.only_observes(&call.tool_name, &call.payload)
    }

    pub(crate) fn prepares_during_workspace_baseline(&self, call: &ToolCall) -> bool {
        self.registry
            .prepares_during_workspace_baseline(&call.tool_name)
    }

    pub(crate) fn is_workspace_independent(&self, call: &ToolCall) -> bool {
        self.registry.is_workspace_independent(&call.tool_name)
    }

    pub(crate) fn delegates_workspace_admission(&self, call: &ToolCall) -> bool {
        self.registry
            .delegates_workspace_admission(&call.tool_name, &call.payload)
    }

    pub(crate) fn native_addition_paths(&self, call: &ToolCall) -> Option<Vec<std::path::PathBuf>> {
        self.registry
            .native_addition_paths(&call.tool_name, &call.payload)
    }

    pub(crate) async fn prepare_hook_input(
        &self,
        invocation: ToolInvocation,
        dispatch_state: &ToolDispatchState,
    ) -> Result<(ToolCall, Option<String>), FunctionCallError> {
        // Both direct and nested dispatch prepare their invocation here before
        // any tool preparation or PreToolUse hook can have effects.
        let turn = &invocation.step_context.turn;
        if let Err(message) = ApprovalPromptContext::from_model_info(&turn.model_info)
            .custom_on_request_policy(turn.approval_policy.value())
        {
            return Err(FunctionCallError::RequiredOperationBlocked(message.to_string()));
        }
        let (invocation, notice) = self.registry.prepare_hook_input(invocation, dispatch_state).await?;
        Ok((
            ToolCall {
                tool_name: invocation.tool_name,
                call_id: invocation.call_id,
                payload: invocation.payload,
            },
            notice,
        ))
    }

    pub(crate) fn post_tool_use_hook_may_run(&self, invocation: &ToolInvocation) -> bool {
        self.registry.post_tool_use_hook_may_run(invocation)
    }

    #[instrument(level = "trace", skip_all, err)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn dispatch_tool_call_with_terminal_outcome(
        &self,
        session: Arc<Session>,
        step_context: Arc<StepContext>,
        cancellation_token: CancellationToken,
        tracker: SharedTurnDiffTracker,
        call: ToolCall,
        hook_notice: Option<String>,
        deferred_name: Option<ToolName>,
        source: ToolCallSource,
        dispatch_state: Arc<ToolDispatchState>,
    ) -> Result<AnyToolResult, FunctionCallError> {
        let _completion_guard = ToolDispatchCompletionGuard(Arc::clone(&dispatch_state));
        if let Some(name) = deferred_name
            && !step_context.turn.deferred_tool_is_activated(&name)
        {
            // Activate the public capability, not its private operation owner.
            step_context.turn.activate_deferred_tools(std::iter::once(name.clone()));
            if !step_context.turn.deferred_tool_is_activated(&name) {
                return Err(FunctionCallError::RespondToModel(format!(
                    "tool `{name}` is deferred but its current capability revision is unavailable; refresh tool discovery"
                )));
            }
        }
        let authorization_state_started = Instant::now();
        let class = self.classify_tool_name(&call.tool_name);
        let authorization_result = authorize_bound_typed_tool_call(
            session.as_ref(),
            step_context.as_ref(),
            &call.tool_name,
            &call.payload,
            class,
            &self.registry.semantic_tool_name(&call.tool_name).name,
            true,
        )
        .await;
        record_authorization_state_coordination(authorization_state_started.elapsed());
        authorization_result?;
        // Only work that yields evidence can stand in for a refused operation.
        // A Code Mode cell is not that work; its nested calls arrive here themselves.
        let refusals = matches!(
            class,
            TypedToolClass::ReadSearch | TypedToolClass::Shell | TypedToolClass::StructuredEdit
        )
        .then(|| step_context.turn.extension_data.get::<CapabilityRefusals>())
        .flatten();
        let ToolCall {
            tool_name,
            call_id,
            payload,
        } = call;

        let invocation = ToolInvocation {
            session,
            step_context,
            cancellation_token,
            tracker,
            call_id,
            tool_name,
            source,
            payload,
        };

        let result = self
            .registry
            .dispatch_any_with_terminal_outcome(invocation, hook_notice, Arc::clone(&dispatch_state))
            .await;
        if let Some(refusals) = refusals
            && result.as_ref().is_ok_and(|output| {
                output.outcome_for_logging() == codex_tools::ToolOutputOutcome::Success
            })
        {
            refusals.record_permitted_work();
        }
        result
    }
}
