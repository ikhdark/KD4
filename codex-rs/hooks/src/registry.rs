use std::collections::HashSet;

use codex_config::ConfigLayerStack;
use codex_plugin::PluginHookSource;
use tokio::process::Command;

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
use crate::types::Hook;
use crate::types::HookEvent;
use crate::types::HookPayload;
use crate::types::HookResponse;

#[derive(Default, Clone)]
pub struct HooksConfig {
    pub legacy_notify_argv: Option<Vec<String>>,
    pub mutating_finalizer: bool,
    pub feature_enabled: bool,
    pub bypass_hook_trust: bool,
    pub config_layer_stack: Option<ConfigLayerStack>,
    pub plugin_hook_sources: Vec<PluginHookSource>,
    pub plugin_hook_load_warnings: Vec<String>,
    pub shell_program: Option<String>,
    pub shell_args: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookListOutcome {
    pub hooks: Vec<HookListEntry>,
    pub warnings: Vec<String>,
}

#[derive(Clone)]
pub struct Hooks {
    after_agent: Vec<Hook>,
    engine: ClaudeHooksEngine,
}

impl Default for Hooks {
    fn default() -> Self {
        Self::new(HooksConfig::default())
    }
}

impl Hooks {
    pub fn new(config: HooksConfig) -> Self {
        // Legacy executables obey the same managed provenance rule as the
        // modern engine, including when that engine's feature is disabled.
        let managed_only = config.config_layer_stack.as_ref().is_some_and(|stack| {
            stack.requirements().allow_managed_hooks_only.as_ref().is_some_and(|requirement| requirement.value)
        });
        let legacy_allowed = !managed_only || config.config_layer_stack.as_ref().is_some_and(|stack| {
            stack.layers_high_to_low().into_iter()
                .find(|layer| layer.config.get("notify").is_some())
                .is_some_and(|layer| {
                    let argv: Result<Vec<String>, _> = layer.config["notify"].clone().try_into();
                    crate::engine::discovery::hook_metadata_for_config_layer_source(&layer.name).1
                        && argv.ok().as_ref() == config.legacy_notify_argv.as_ref()
                })
        });
        let mut warnings = config.plugin_hook_load_warnings;
        if !legacy_allowed && config.legacy_notify_argv.as_ref().is_some_and(|argv| !argv.is_empty()) {
            warnings.push("legacy notify disabled: managed hooks only requires managed configuration provenance".to_owned());
        }
        let after_agent = config
            .legacy_notify_argv
            .filter(|_| legacy_allowed)
            .filter(|argv| !argv.is_empty() && !argv[0].is_empty())
            .map(|argv| {
                if config.mutating_finalizer {
                    crate::mutating_finalizer_hook(argv)
                } else {
                    crate::notify_hook(argv)
                }
            })
            .into_iter()
            .collect();
        let engine = ClaudeHooksEngine::new(
            config.feature_enabled,
            config.bypass_hook_trust,
            config.config_layer_stack.as_ref(),
            config.plugin_hook_sources,
            warnings,
            CommandShell {
                program: config.shell_program.unwrap_or_default(),
                args: config.shell_args,
                mcp_executor: None,
            },
        );
        Self {
            after_agent,
            engine,
        }
    }

    pub fn with_mcp_executor(mut self, executor: std::sync::Arc<dyn crate::mcp::HookMcpExecutor>) -> Self {
        self.engine = self.engine.with_mcp_executor(executor);
        self
    }

    pub fn startup_warnings(&self) -> &[String] {
        self.engine.warnings()
    }

    pub fn has_legacy_after_agent_hooks(&self) -> bool {
        !self.after_agent.is_empty()
    }

    /// Keeps the `once_per` run history of the hook set this one replaces, so a
    /// config refresh does not re-admit handlers that already ran in their scope.
    pub fn with_run_history_from(mut self, previous: &Hooks) -> Self {
        self.engine.inherit_scoped_runs(&previous.engine);
        self
    }

    fn hooks_for_event(&self, hook_event: &HookEvent) -> &[Hook] {
        match hook_event {
            HookEvent::AfterAgent { .. } => &self.after_agent,
        }
    }

    pub async fn dispatch(&self, hook_payload: HookPayload) -> Vec<HookResponse> {
        let hooks = self.hooks_for_event(&hook_payload.hook_event);
        let mut outcomes = Vec::with_capacity(hooks.len());
        for hook in hooks {
            let outcome = hook.execute(&hook_payload).await;
            let should_abort_operation = outcome.result.should_abort_operation();
            outcomes.push(outcome);
            if should_abort_operation {
                break;
            }
        }

        outcomes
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
        self.engine.run_pre_tool_use(request).await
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

pub fn list_hooks(config: HooksConfig) -> HookListOutcome {
    if !config.feature_enabled {
        return HookListOutcome::default();
    }

    let discovered = crate::engine::discovery::discover_handlers(
        config.config_layer_stack.as_ref(),
        config.plugin_hook_sources,
        config.plugin_hook_load_warnings,
        config.bypass_hook_trust,
        crate::engine::discovery::DiscoveryMode::Listing,
    );
    HookListOutcome {
        hooks: discovered.hook_entries,
        warnings: discovered.warnings,
    }
}

pub fn command_from_argv(argv: &[String]) -> Option<Command> {
    let (program, args) = argv.split_first()?;
    if program.is_empty() {
        return None;
    }
    let mut command = Command::new(program);
    command.args(args);
    Some(command)
}
