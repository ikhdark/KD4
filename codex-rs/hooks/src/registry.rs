use std::collections::HashSet;
use std::path::PathBuf;

use codex_config::ConfigLayerStack;
use codex_plugin::PluginHookSource;

use crate::engine::ClaudeHooksEngine;
use crate::engine::CommandShell;
use crate::engine::HookListEntry;
use crate::events::common::ContextInjectingHookOutcome;
use crate::events::common::StatelessHookOutcome;
use crate::events::compact::PostCompactRequest;
use crate::events::compact::PreCompactRequest;
use crate::events::interrupt::InterruptOutcome;
use crate::events::interrupt::InterruptRequest;
use crate::events::permission_request::PermissionRequestOutcome;
use crate::events::permission_request::PermissionRequestRequest;
use crate::events::post_tool_use::PostToolUseOutcome;
use crate::events::post_tool_use::PostToolUseRequest;
use crate::events::pre_tool_use::PreToolUseOutcome;
use crate::events::pre_tool_use::PreToolUseRequest;
use crate::events::session_start::SessionStartRequest;
use crate::events::stop::StopOutcome;
use crate::events::stop::StopRequest;
use crate::events::user_prompt_submit::UserPromptSubmitRequest;

#[derive(Default, Clone)]
pub struct HooksConfig {
    pub bypass_hook_trust: bool,
    pub config_layer_stack: Option<ConfigLayerStack>,
    pub plugin_hook_sources: Vec<PluginHookSource>,
    pub plugin_hook_load_warnings: Vec<String>,
    /// Canonical executable from the host's PowerShell 7 resolver, if available.
    pub pwsh_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookListOutcome {
    pub hooks: Vec<HookListEntry>,
    /// Warnings encountered during hook discovery.
    pub warnings: Vec<String>,
}

#[derive(Clone)]
pub struct Hooks {
    engine: ClaudeHooksEngine,
}

impl Default for Hooks {
    fn default() -> Self {
        Self::new(HooksConfig::default())
    }
}

impl Hooks {
    pub fn new(config: HooksConfig) -> Self {
        let engine = ClaudeHooksEngine::new(
            config.bypass_hook_trust,
            config.config_layer_stack.as_ref(),
            config.plugin_hook_sources,
            config.plugin_hook_load_warnings,
            CommandShell {
                pwsh_path: config.pwsh_path,
                mcp_executor: None,
            },
        );
        Self { engine }
    }

    pub fn with_mcp_executor(mut self, executor: std::sync::Arc<dyn crate::mcp::HookMcpExecutor>) -> Self {
        self.engine = self.engine.with_mcp_executor(executor);
        self
    }

    /// Deliver complete hook outputs to a host that owns model-context admission
    /// and durable source recovery. Standalone callers retain local spilling.
    #[must_use]
    pub fn with_host_managed_output(mut self) -> Self {
        self.engine.use_host_managed_output();
        self
    }

    pub fn startup_warnings(&self) -> &[String] {
        self.engine.warnings()
    }

    /// Keeps the `once_per` run history of the hook set this one replaces, so a
    /// config refresh does not re-admit handlers that already ran in their scope.
    pub fn with_run_history_from(mut self, previous: &Hooks) -> Self {
        self.engine.inherit_scoped_runs(&previous.engine);
        self
    }

    /// Releases completed-turn claims without disturbing session-scoped limits.
    pub fn finish_turn(&self, session_id: codex_protocol::ThreadId, turn_id: &str) {
        self.engine.finish_turn(session_id, turn_id);
    }

    /// Previews the handlers `run_session_start` would spawn with the same `turn_id`.
    pub fn preview_session_start(
        &self,
        request: &SessionStartRequest,
        turn_id: Option<&str>,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_session_start(request, turn_id)
    }

    pub fn preview_pre_tool_use(
        &self,
        request: &PreToolUseRequest,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_pre_tool_use(request)
    }

    pub fn preview_permission_request(
        &self,
        request: &PermissionRequestRequest,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_permission_request(request)
    }

    pub fn plan_post_tool_use(
        &self,
        tool_name: &str,
        matcher_aliases: &[String],
    ) -> crate::PostToolUsePlan {
        self.engine.plan_post_tool_use(tool_name, matcher_aliases)
    }

    pub fn preview_planned_post_tool_use(
        &self,
        plan: &crate::PostToolUsePlan,
        request: &PostToolUseRequest,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_planned_post_tool_use(plan, request)
    }

    pub async fn run_session_start(
        &self,
        request: SessionStartRequest,
        turn_id: Option<String>,
    ) -> ContextInjectingHookOutcome {
        self.engine.run_session_start(request, turn_id).await
    }

    pub async fn run_pre_tool_use(&self, request: PreToolUseRequest) -> PreToolUseOutcome {
        self.engine.run_pre_tool_use(request, Vec::new).await
    }

    /// Snapshots tool history only after an admitted handler needs it. A
    /// nonempty history already supplied in the request takes precedence.
    pub async fn run_pre_tool_use_with_tool_history(
        &self,
        request: PreToolUseRequest,
        tool_history: impl FnOnce() -> Vec<String>,
    ) -> PreToolUseOutcome {
        self.engine.run_pre_tool_use(request, tool_history).await
    }

    pub async fn run_permission_request(
        &self,
        request: PermissionRequestRequest,
    ) -> PermissionRequestOutcome {
        self.engine.run_permission_request(request).await
    }

    pub async fn run_planned_post_tool_use(
        &self,
        plan: crate::PostToolUsePlan,
        request: PostToolUseRequest,
    ) -> PostToolUseOutcome {
        self.engine.run_planned_post_tool_use(plan, request).await
    }

    pub fn preview_pre_compact(
        &self,
        request: &PreCompactRequest,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_pre_compact(request)
    }

    pub async fn run_pre_compact(&self, request: PreCompactRequest) -> StatelessHookOutcome {
        self.engine.run_pre_compact(request).await
    }

    pub fn preview_post_compact(
        &self,
        request: &PostCompactRequest,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_post_compact(request)
    }

    pub async fn run_post_compact(&self, request: PostCompactRequest) -> StatelessHookOutcome {
        self.engine.run_post_compact(request).await
    }

    pub fn has_handler_for(&self, event_name: codex_protocol::protocol::HookEventName) -> bool {
        self.engine.has_handler_for(event_name)
    }

    /// Checks terminal-hook presence without counting unused plugin runtimes.
    pub fn has_terminal_handler_for(
        &self,
        event_name: codex_protocol::protocol::HookEventName,
        dispatched_mcp_servers: &HashSet<String>,
    ) -> bool {
        self.engine
            .has_terminal_handler_for(event_name, dispatched_mcp_servers)
    }

    /// Matcher-aware form of `has_handler_for(PreToolUse)` for one tool identity.
    pub fn has_pre_tool_use_handler_for(
        &self,
        tool_name: &str,
        matcher_aliases: &[String],
    ) -> bool {
        self.engine
            .has_pre_tool_use_handler_for(tool_name, matcher_aliases)
    }

    pub fn preview_user_prompt_submit(
        &self,
        request: &UserPromptSubmitRequest,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_user_prompt_submit(request)
    }

    pub async fn run_user_prompt_submit(
        &self,
        request: UserPromptSubmitRequest,
    ) -> ContextInjectingHookOutcome {
        self.engine.run_user_prompt_submit(request).await
    }

    pub fn preview_stop(
        &self,
        request: &StopRequest,
        dispatched_mcp_servers: &HashSet<String>,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_stop(request, dispatched_mcp_servers)
    }

    pub async fn run_stop(
        &self,
        request: StopRequest,
        dispatched_mcp_servers: &HashSet<String>,
    ) -> StopOutcome {
        self.engine.run_stop(request, dispatched_mcp_servers).await
    }

    pub fn preview_interrupt(
        &self,
        session_id: codex_protocol::ThreadId,
        turn_id: &str,
        dispatched_mcp_servers: &HashSet<String>,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine
            .preview_interrupt(session_id, turn_id, dispatched_mcp_servers)
    }

    pub async fn run_interrupt(
        &self,
        request: InterruptRequest,
        dispatched_mcp_servers: &HashSet<String>,
    ) -> InterruptOutcome {
        self.engine
            .run_interrupt(request, dispatched_mcp_servers)
            .await
    }
}

/// Lists configured hook handlers and discovery warnings.
pub fn list_hooks(config: HooksConfig) -> HookListOutcome {
    discover_hook_listing(config, &|| false)
}

/// Runs blocking discovery with caller-owned cancellation. A cancelled list
/// is not a complete view and must not be used to update approval state.
pub fn list_hooks_cancellable(
    config: HooksConfig,
    cancelled: &dyn Fn() -> bool,
) -> Option<HookListOutcome> {
    if cancelled() {
        return None;
    }
    let outcome = discover_hook_listing(config, cancelled);
    (!cancelled()).then_some(outcome)
}

fn discover_hook_listing(config: HooksConfig, cancelled: &dyn Fn() -> bool) -> HookListOutcome {
    let discovered = crate::engine::discovery::discover_handlers_with_cancel(
        config.config_layer_stack.as_ref(),
        config.plugin_hook_sources,
        config.plugin_hook_load_warnings,
        config.bypass_hook_trust,
        crate::engine::discovery::DiscoveryMode::Listing,
        cancelled,
    );
    HookListOutcome {
        hooks: discovered.hook_entries,
        warnings: discovered.warnings,
    }
}
