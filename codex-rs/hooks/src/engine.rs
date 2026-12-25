pub(crate) mod command_runner;
pub(crate) mod discovery;
pub(crate) mod dispatcher;
pub(crate) mod output_parser;
pub(crate) mod plugin_trust;
mod scoped_runs;

pub(crate) use scoped_runs::ClaimedHandler;
pub(crate) use scoped_runs::HookExecution;
pub(crate) use scoped_runs::OncePerLimit;
use scoped_runs::RunScope;
pub(crate) use scoped_runs::ScopedRunGate;
pub(crate) use scoped_runs::ScopedRuns;
pub use scoped_runs::observe_command_effects;

use crate::events::added_context::ContextInjectingHookOutcome;
use crate::events::common::StatelessHookOutcome;
use crate::events::compact::CompactRequest;
use crate::events::compact::PostCompactRequest;
use crate::events::compact::PreCompactRequest;
use crate::events::interrupt::InterruptOutcome;
use crate::events::interrupt::InterruptRequest;
use crate::events::permission_request::PermissionRequestOutcome;
use crate::events::permission_request::PermissionRequestRequest;
use crate::events::post_tool_use::PostToolUseOutcome;
use crate::events::post_tool_use::PostToolUsePlan;
use crate::events::post_tool_use::PostToolUseRequest;
use crate::events::pre_tool_use::PreToolUseOutcome;
use crate::events::pre_tool_use::PreToolUseRequest;
use crate::events::session_start::SessionStartRequest;
use crate::events::stop::StopOutcome;
use crate::events::stop::StopRequest;
use crate::events::user_prompt_submit::UserPromptSubmitRequest;
use crate::output_spill::HookOutputSpiller;
use codex_config::ConfigLayerStack;
use codex_plugin::PluginHookSource;
use codex_protocol::ThreadId;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookHandlerType;
use codex_protocol::protocol::HookRunSummary;
use codex_protocol::protocol::HookSource;
use codex_protocol::protocol::HookTrustStatus;
use codex_utils_absolute_path::AbsolutePathBuf;
use futures::future::BoxFuture;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

/// The host's shell. A session starts before it has located PowerShell 7, so a
/// command hook asks for its command line when it runs.
pub trait HookShell: Send + Sync {
    /// Program and arguments that run `script`, write UTF-8 and report the exit
    /// code of the hook's own program. Exit 2 is a hook's decision to block.
    fn command_line<'a>(&'a self, script: &'a str) -> BoxFuture<'a, anyhow::Result<Vec<String>>>;
}

#[derive(Clone)]
pub(crate) struct CommandShell {
    pub host: Option<Arc<dyn HookShell>>,
    pub mcp_executor: Option<Arc<dyn crate::mcp::HookMcpExecutor>>,
}

#[derive(Debug, Clone)]
pub(crate) struct ConfiguredHandler {
    pub event_name: codex_protocol::protocol::HookEventName,
    pub matcher: Option<crate::matcher::HookMatcher>,
    pub command: String,
    pub mcp_tool: Option<crate::mcp::McpHookTarget>,
    pub timeout_sec: u64,
    pub status_message: Option<String>,
    pub source_path: AbsolutePathBuf,
    pub source: HookSource,
    pub display_order: i64,
    pub env: HashMap<String, String>,
    /// Approved plugin contents, re-verified before each command or MCP execution.
    pub plugin_trust: Option<plugin_trust::PluginHookTrust>,
    pub(crate) workspace_access: Option<tokio::sync::watch::Receiver<codex_config::types::WorkspacePluginPolicy>>,
}

impl ConfiguredHandler {
    pub(crate) fn admitted(&self) -> bool {
        self.workspace_access.as_ref().is_none_or(|access| access.borrow().enabled)
    }

    pub fn run_id(&self) -> String {
        hook_run_id(self.event_name, self.display_order, &self.source_path)
    }

    /// The REPL turn_ended endpoints clean up per-turn runtime state. They are
    /// repeatable notifications, not work on the user's files.
    fn runtime_cleanup(&self) -> Option<&crate::mcp::McpHookTarget> {
        self.mcp_tool.as_ref().filter(|target| {
            self.source == HookSource::Plugin
                && matches!(
                    (target.server.as_str(), target.tool.as_str()),
                    ("node_repl" | "cua_repl", "turn_ended")
                )
        })
    }

    pub(crate) fn can_change_workspace(&self) -> bool {
        self.runtime_cleanup().is_none()
    }

    fn applies_to_terminal_event(&self, dispatched_mcp_servers: &HashSet<String>) -> bool {
        // Browser and Chrome share node_repl; independent hook endpoints can
        // still intentionally notify a service the turn did not call.
        self.runtime_cleanup()
            .is_none_or(|target| dispatched_mcp_servers.contains(&target.server))
    }
}

/// Stable handler identity shared by run summaries and per-scope run gating.
pub(crate) fn hook_run_id(
    event_name: HookEventName,
    display_order: i64,
    source_path: &AbsolutePathBuf,
) -> String {
    format!(
        "{}:{}:{}",
        event_name_label(event_name),
        display_order,
        source_path.display()
    )
}

fn event_name_label(event_name: HookEventName) -> &'static str {
    match event_name {
        HookEventName::PreToolUse => "pre-tool-use",
        HookEventName::PermissionRequest => "permission-request",
        HookEventName::PostToolUse => "post-tool-use",
        HookEventName::PreCompact => "pre-compact",
        HookEventName::PostCompact => "post-compact",
        HookEventName::SessionStart => "session-start",
        HookEventName::UserPromptSubmit => "user-prompt-submit",
        HookEventName::SubagentStart => "subagent-start",
        HookEventName::SubagentStop => "subagent-stop",
        HookEventName::Stop => "stop",
        HookEventName::Interrupt => "interrupt",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookListEntry {
    pub key: String,
    pub event_name: HookEventName,
    pub handler_type: HookHandlerType,
    pub matcher: Option<String>,
    pub command: Option<String>,
    pub timeout_sec: u64,
    pub status_message: Option<String>,
    pub source_path: AbsolutePathBuf,
    pub source: HookSource,
    pub plugin_id: Option<String>,
    pub display_order: i64,
    pub enabled: bool,
    pub is_managed: bool,
    pub current_hash: String,
    pub trust_status: HookTrustStatus,
}

#[derive(Clone)]
pub(crate) struct ClaudeHooksEngine {
    handlers: Arc<[ConfiguredHandler]>,
    warnings: Vec<String>,
    shell: CommandShell,
    output_spiller: Option<HookOutputSpiller>,
    once_per: Arc<HashMap<String, OncePerLimit>>,
    scoped_runs: Arc<ScopedRuns>,
}

impl ClaudeHooksEngine {
    pub(crate) fn new(
        bypass_hook_trust: bool,
        config_layer_stack: Option<&ConfigLayerStack>,
        plugin_hook_sources: Vec<PluginHookSource>,
        plugin_hook_load_warnings: Vec<String>,
        shell: CommandShell,
    ) -> Self {
        let discovered = discovery::discover_handlers(
            config_layer_stack,
            plugin_hook_sources,
            plugin_hook_load_warnings,
            bypass_hook_trust,
            discovery::DiscoveryMode::Runtime,
        );
        Self {
            handlers: discovered.handlers.into(),
            warnings: discovered.warnings,
            shell,
            output_spiller: Some(HookOutputSpiller::new()),
            once_per: Arc::new(discovered.once_per),
            scoped_runs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) fn bind_workspace_access(&mut self, access: tokio::sync::watch::Receiver<codex_config::types::WorkspacePluginPolicy>) {
        for handler in Arc::make_mut(&mut self.handlers) {
            if handler.source == HookSource::Plugin {
                handler.workspace_access = Some(access.clone());
            }
        }
    }

    pub(crate) fn with_mcp_executor(mut self, executor: Arc<dyn crate::mcp::HookMcpExecutor>) -> Self {
        self.shell.mcp_executor = Some(executor);
        self
    }

    pub(crate) fn use_host_managed_output(&mut self) {
        self.output_spiller = None;
    }

    /// Shares `once_per` run history with the engine this one replaces.
    pub(crate) fn inherit_scoped_runs(&mut self, previous: &Self) {
        self.scoped_runs = Arc::clone(&previous.scoped_runs);
    }

    pub(crate) fn finish_turn(&self, session_id: ThreadId, turn_id: &str) {
        self.scoped_runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&RunScope::Turn(session_id, turn_id.to_owned()));
    }

    fn scoped_run_gate(&self, session_id: ThreadId, turn_id: &str) -> ScopedRunGate<'_> {
        ScopedRunGate::new(&self.once_per, &self.scoped_runs, session_id, turn_id)
    }

    pub(crate) fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub(crate) fn has_handler_for(&self, event_name: HookEventName) -> bool {
        self.handlers
            .iter()
            .any(|handler| handler.event_name == event_name && handler.admitted())
    }

    pub(crate) fn has_terminal_handler_for(
        &self,
        event_name: HookEventName,
        dispatched_mcp_servers: &HashSet<String>,
    ) -> bool {
        self.handlers.iter().any(|handler| {
            handler.event_name == event_name && handler.admitted()
                && handler.applies_to_terminal_event(dispatched_mcp_servers)
        })
    }

    pub(crate) fn has_pre_tool_use_handler_for(
        &self,
        tool_name: &str,
        matcher_aliases: &[String],
    ) -> bool {
        crate::events::pre_tool_use::has_matching_handler(
            &self.handlers,
            tool_name,
            matcher_aliases,
        )
    }

    pub(crate) fn preview_session_start(
        &self,
        request: &SessionStartRequest,
        turn_id: Option<&str>,
    ) -> Vec<HookRunSummary> {
        let gate = self.scoped_run_gate(request.session_id, request.scope_turn_id(turn_id));
        crate::events::session_start::preview(&self.handlers, request, &gate)
    }

    pub(crate) fn preview_pre_tool_use(&self, request: &PreToolUseRequest) -> Vec<HookRunSummary> {
        let gate = self.scoped_run_gate(request.session_id, &request.turn_id);
        crate::events::pre_tool_use::preview(&self.handlers, request, &gate)
    }

    pub(crate) fn preview_permission_request(
        &self,
        request: &PermissionRequestRequest,
    ) -> Vec<HookRunSummary> {
        let gate = self.scoped_run_gate(request.session_id, &request.turn_id);
        crate::events::permission_request::preview(&self.handlers, request, &gate)
    }

    pub(crate) fn plan_post_tool_use(
        &self,
        tool_name: &str,
        matcher_aliases: &[String],
    ) -> PostToolUsePlan {
        crate::events::post_tool_use::plan(
            &self.handlers,
            &self.once_per,
            &self.scoped_runs,
            tool_name,
            matcher_aliases,
        )
    }

    pub(crate) fn preview_planned_post_tool_use(
        &self,
        plan: &PostToolUsePlan,
        request: &PostToolUseRequest,
    ) -> Vec<HookRunSummary> {
        crate::events::post_tool_use::preview(plan, request)
    }

    pub(crate) async fn run_session_start(
        &self,
        request: SessionStartRequest,
        turn_id: Option<String>,
    ) -> ContextInjectingHookOutcome {
        let session_id = request.session_id;
        let scope_turn_id = request.scope_turn_id(turn_id.as_deref()).to_string();
        let gate = self.scoped_run_gate(session_id, &scope_turn_id);
        let mut outcome =
            crate::events::session_start::run(&self.handlers, &self.shell, request, turn_id, &gate)
                .await;
        outcome.additional_contexts = self
            .maybe_spill_texts(session_id, outcome.additional_contexts)
            .await;
        outcome
    }

    pub(crate) async fn run_pre_tool_use(
        &self,
        request: PreToolUseRequest,
        tool_history: impl FnOnce() -> Vec<String>,
    ) -> PreToolUseOutcome {
        let session_id = request.session_id;
        let gate = self.scoped_run_gate(session_id, &request.turn_id);
        let mut outcome =
            crate::events::pre_tool_use::run(&self.handlers, &self.shell, request, &gate, tool_history)
                .await;
        outcome.block_reason = self.maybe_spill_text(session_id, outcome.block_reason).await;
        outcome.additional_contexts = self
            .maybe_spill_texts(session_id, outcome.additional_contexts)
            .await;
        outcome
    }

    pub(crate) async fn run_permission_request(
        &self,
        request: PermissionRequestRequest,
    ) -> PermissionRequestOutcome {
        let session_id = request.session_id;
        let gate = self.scoped_run_gate(session_id, &request.turn_id);
        let mut outcome =
            crate::events::permission_request::run(&self.handlers, &self.shell, request, &gate).await;
        if let Some(spiller) = &self.output_spiller
            && let Some(crate::events::permission_request::PermissionRequestDecision::Deny { message }) =
                &mut outcome.decision
        {
            *message = spiller
                .maybe_spill_text(session_id, std::mem::take(message))
                .await;
        }
        outcome
    }

    pub(crate) async fn run_planned_post_tool_use(
        &self,
        plan: PostToolUsePlan,
        request: PostToolUseRequest,
    ) -> PostToolUseOutcome {
        let session_id = request.session_id;
        let mut outcome = crate::events::post_tool_use::run(plan, &self.shell, request).await;
        outcome.additional_contexts = self
            .maybe_spill_texts(session_id, outcome.additional_contexts)
            .await;
        outcome.feedback_message = self
            .maybe_spill_text(session_id, outcome.feedback_message)
            .await;
        outcome
    }

    pub(crate) fn preview_pre_compact(&self, request: &PreCompactRequest) -> Vec<HookRunSummary> {
        let gate = self.scoped_run_gate(request.session_id, &request.turn_id);
        CompactRequest::Pre(request).preview(&self.handlers, &gate)
    }

    pub(crate) async fn run_pre_compact(&self, request: PreCompactRequest) -> StatelessHookOutcome {
        let gate = self.scoped_run_gate(request.session_id, &request.turn_id);
        CompactRequest::Pre(&request).run(&self.handlers, &self.shell, &gate).await
    }

    pub(crate) fn preview_post_compact(&self, request: &PostCompactRequest) -> Vec<HookRunSummary> {
        let gate = self.scoped_run_gate(request.session_id, &request.turn_id);
        CompactRequest::Post(request).preview(&self.handlers, &gate)
    }

    pub(crate) async fn run_post_compact(
        &self,
        request: PostCompactRequest,
    ) -> StatelessHookOutcome {
        let gate = self.scoped_run_gate(request.session_id, &request.turn_id);
        CompactRequest::Post(&request).run(&self.handlers, &self.shell, &gate).await
    }

    pub(crate) fn preview_user_prompt_submit(
        &self,
        request: &UserPromptSubmitRequest,
    ) -> Vec<HookRunSummary> {
        let gate = self.scoped_run_gate(request.session_id, &request.turn_id);
        crate::events::user_prompt_submit::preview(&self.handlers, &gate)
    }

    pub(crate) async fn run_user_prompt_submit(
        &self,
        request: UserPromptSubmitRequest,
    ) -> ContextInjectingHookOutcome {
        let session_id = request.session_id;
        let gate = self.scoped_run_gate(session_id, &request.turn_id);
        let mut outcome =
            crate::events::user_prompt_submit::run(&self.handlers, &self.shell, request, &gate)
                .await;
        outcome.additional_contexts = self
            .maybe_spill_texts(session_id, outcome.additional_contexts)
            .await;
        outcome
    }

    pub(crate) fn preview_stop(
        &self,
        request: &StopRequest,
        dispatched_mcp_servers: &HashSet<String>,
    ) -> Vec<HookRunSummary> {
        let gate = self
            .scoped_run_gate(request.session_id, &request.turn_id)
            .with_terminal_mcp_servers(dispatched_mcp_servers);
        crate::events::stop::preview(&self.handlers, request, &gate)
    }

    pub(crate) async fn run_stop(
        &self,
        request: StopRequest,
        dispatched_mcp_servers: &HashSet<String>,
    ) -> StopOutcome {
        let session_id = request.session_id;
        let gate = self
            .scoped_run_gate(session_id, &request.turn_id)
            .with_terminal_mcp_servers(dispatched_mcp_servers);
        let mut outcome =
            crate::events::stop::run(&self.handlers, &self.shell, request, &gate).await;
        outcome.continuation_fragments = self
            .maybe_spill_prompt_fragments(session_id, outcome.continuation_fragments)
            .await;
        outcome
    }

    pub(crate) fn preview_interrupt(
        &self,
        session_id: ThreadId,
        turn_id: &str,
        dispatched_mcp_servers: &HashSet<String>,
    ) -> Vec<HookRunSummary> {
        let gate = self
            .scoped_run_gate(session_id, turn_id)
            .with_terminal_mcp_servers(dispatched_mcp_servers);
        crate::events::interrupt::preview(&self.handlers, &gate)
    }

    pub(crate) async fn run_interrupt(
        &self,
        request: InterruptRequest,
        dispatched_mcp_servers: &HashSet<String>,
    ) -> InterruptOutcome {
        let gate = self
            .scoped_run_gate(request.session_id, &request.turn_id)
            .with_terminal_mcp_servers(dispatched_mcp_servers);
        crate::events::interrupt::run(&self.handlers, &self.shell, request, &gate).await
    }

    async fn maybe_spill_texts(&self, session_id: ThreadId, texts: Vec<String>) -> Vec<String> {
        match &self.output_spiller {
            Some(spiller) => spiller.maybe_spill_texts(session_id, texts).await,
            None => texts,
        }
    }

    async fn maybe_spill_text(&self, session_id: ThreadId, text: Option<String>) -> Option<String> {
        match (&self.output_spiller, text) {
            (Some(spiller), Some(text)) => Some(spiller.maybe_spill_text(session_id, text).await),
            (_, text) => text,
        }
    }

    async fn maybe_spill_prompt_fragments(
        &self,
        session_id: ThreadId,
        fragments: Vec<codex_protocol::items::HookPromptFragment>,
    ) -> Vec<codex_protocol::items::HookPromptFragment> {
        match &self.output_spiller {
            Some(spiller) => spiller.maybe_spill_prompt_fragments(session_id, fragments).await,
            None => fragments,
        }
    }
}
