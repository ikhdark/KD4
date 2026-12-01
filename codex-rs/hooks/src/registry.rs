use std::collections::HashSet;

use codex_config::ConfigLayerEntry;
use codex_config::ConfigLayerStack;
use codex_config::config_toml::AfterAgentPolicy;
use codex_plugin::PluginHookSource;
use codex_protocol::protocol::HookSource;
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
    /// Discovery warnings and the separate legacy AfterAgent inventory notice.
    /// Legacy notify is not a modern hook approval candidate.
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
        // Legacy executables obey managed provenance even when the modern
        // hook engine's feature is disabled.
        let stack = config.config_layer_stack.as_ref();
        let legacy_allowed = config.legacy_notify_argv.as_deref().is_none_or(|argv| {
            let (_, is_managed) = legacy_notify_provenance(legacy_notify_layer(stack), argv);
            legacy_notify_allowed(stack, is_managed)
        });
        let mut warnings = config.plugin_hook_load_warnings;
        if !legacy_allowed && config.legacy_notify_argv.as_ref().is_some_and(|argv| !argv.is_empty()) {
            warnings.push("legacy notify disabled: managed hooks only requires managed configuration provenance".to_owned());
        }
        let after_agent = config
            .legacy_notify_argv
            .filter(|_| legacy_allowed)
            .filter(|argv| legacy_notify_has_program(argv))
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

    pub fn has_legacy_after_agent_hooks(&self) -> bool {
        !self.after_agent.is_empty()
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

/// Lists modern handlers and reports configured legacy AfterAgent execution
/// through the separate inventory notice in `HookListOutcome::warnings`.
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
    let legacy_notice = legacy_notify_listing_notice(&config);
    if !config.feature_enabled {
        return HookListOutcome {
            warnings: legacy_notice.into_iter().collect(),
            ..HookListOutcome::default()
        };
    }

    let discovered = crate::engine::discovery::discover_handlers_with_cancel(
        config.config_layer_stack.as_ref(),
        config.plugin_hook_sources,
        config.plugin_hook_load_warnings,
        config.bypass_hook_trust,
        crate::engine::discovery::DiscoveryMode::Listing,
        cancelled,
    );
    let mut warnings = discovered.warnings;
    warnings.extend(legacy_notice);
    HookListOutcome {
        hooks: discovered.hook_entries,
        warnings,
    }
}

fn legacy_notify_layer(stack: Option<&ConfigLayerStack>) -> Option<&ConfigLayerEntry> {
    stack?
        .layers_high_to_low()
        .into_iter()
        .find(|layer| layer.config.get("notify").is_some())
}

fn legacy_notify_layer_argv(layer: &ConfigLayerEntry) -> Option<Vec<String>> {
    layer.config.get("notify")?.clone().try_into().ok()
}

fn legacy_notify_provenance(layer: Option<&ConfigLayerEntry>, argv: &[String]) -> (HookSource, bool) {
    let Some(layer) = layer else {
        return (HookSource::Unknown, false);
    };
    if legacy_notify_layer_argv(layer).as_deref() == Some(argv) {
        crate::engine::discovery::hook_metadata_for_config_layer_source(&layer.name)
    } else {
        (HookSource::Unknown, false)
    }
}

fn legacy_notify_allowed(stack: Option<&ConfigLayerStack>, is_managed: bool) -> bool {
    is_managed
        || !stack.is_some_and(|stack| {
            stack
                .requirements()
                .allow_managed_hooks_only
                .as_ref()
                .is_some_and(|requirement| requirement.value)
        })
}

fn legacy_notify_has_program(argv: &[String]) -> bool {
    argv.first().is_some_and(|program| !program.is_empty())
}

fn legacy_notify_listing_notice(config: &HooksConfig) -> Option<String> {
    let stack = config.config_layer_stack.as_ref();
    let layer = legacy_notify_layer(stack);
    let resolved_argv;
    let (argv, mutating_finalizer) = if let Some(argv) = config.legacy_notify_argv.as_deref() {
        (argv, config.mutating_finalizer)
    } else {
        // The app-server listing supplies the effective config stack rather
        // than the session's explicit legacy settings. Both fields replace
        // at the highest enabled layer that supplies them.
        resolved_argv = legacy_notify_layer_argv(layer?)?;
        let policy = stack?
            .layers_high_to_low()
            .into_iter()
            .find_map(|layer| layer.config.get("after_agent_policy"))
            .and_then(|value| value.clone().try_into::<AfterAgentPolicy>().ok())
            .unwrap_or_default();
        (
            resolved_argv.as_slice(),
            policy == AfterAgentPolicy::MutatingFinalizer,
        )
    };
    if !legacy_notify_has_program(argv) {
        return None;
    }

    let (source, is_managed) = legacy_notify_provenance(layer, argv);
    let mode = if mutating_finalizer {
        "mutating finalizer (awaited)"
    } else {
        "notification (not awaited)"
    };
    let provenance = if is_managed { "managed" } else { "not managed" };
    let disposition = if legacy_notify_allowed(stack, is_managed) {
        "active under legacy configuration (not subject to modern hook approval)"
    } else {
        "disabled: managed hooks only requires managed configuration provenance"
    };
    let source = source.as_snake_case_label();
    Some(format!(
        "Legacy AfterAgent hook: {mode}; provenance: {source} ({provenance}); {disposition}"
    ))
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
