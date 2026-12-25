//! Session-wide mutable state.

use codex_protocol::models::ResponseItem;
use codex_protocol::request_permissions::UriAdditionalPermissionProfile;
use std::collections::HashMap;

use super::AdditionalContextStore;
use super::auto_compact_window::AutoCompactWindow;
use super::auto_compact_window::AutoCompactWindowIds;
use super::auto_compact_window::AutoCompactWindowSnapshot;
use super::permission_grants::PermissionGrants;
use crate::context_manager::ContextManager;
use crate::session::PreviousTurnSettings;
use crate::session::session::SessionConfiguration;
use crate::session::workflow_checkpoint::WorkflowCheckpointState;
use crate::session_startup_prewarm::SessionStartupPrewarmHandle;
use crate::session_startup_prewarm::SessionStartupTransportHandle;
use crate::tool_history::ModelGenerationId;
use crate::tool_history::ToolHistoryState;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::TokenCountEvent;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TokenUsageInfo;
use codex_protocol::protocol::TurnContextItem;
use codex_utils_output_truncation::TruncationPolicy;
use crate::state::context_baseline::ContextBaselineCandidate;
use crate::state::prompt_token_calibration::PromptTokenCalibration;

/// Latest request that cannot establish a conversation prefix (compaction,
/// late recovery or missing usage). Bind publication to both ledger totals
/// and the conversation receipt, never to the mutable local estimate.
struct NonContextReceipt {
    total_token_usage: TokenUsage,
    last_token_usage: TokenUsage,
    usage: TokenUsage,
}

/// Persistent, session-scoped state previously stored directly on `Session`.
pub(crate) struct SessionState {
    pub(crate) session_configuration: SessionConfiguration,
    pub(crate) history: ContextManager,
    /// Runtime-authored pin only: imported/replayed controls never establish it.
    pub(crate) reasoning_effort_pin: Option<(
        String,
        u64,
        codex_protocol::openai_models::ReasoningEffort,
        codex_protocol::openai_models::ReasoningEffort,
    )>,
    pub(super) rate_limits: HashMap<String, RateLimitSnapshot>,
    pub(super) active_rate_limit_id: Option<String>,
    pub(super) account_only_rate_limits: Option<RateLimitSnapshot>,
    pub(super) rate_limit_account: Option<crate::responses_retry::AccountChangeIdentity>,
    /// Latest receipt independent of the active history; see `published_token_info`.
    latest_non_context_receipt: Option<NonContextReceipt>,
    /// Usage and rate limits carried by the last published `TokenCount`.
    last_published_token_info: Option<TokenUsageInfo>,
    pub(super) last_published_rate_limits: Option<RateLimitSnapshot>,
    pub(crate) prompt_token_calibration: PromptTokenCalibration,
    /// Rent already paid for each selected output in the current sampling prefix.
    pub(crate) proactive_retirement_rent_by_call: HashMap<String, u64>,
    pub(crate) additional_context: AdditionalContextStore,
    /// Settings used by the latest regular user turn, used for turn-to-turn
    /// model handling on subsequent regular turns (including full-context
    /// reinjection after resume or `/compact`).
    previous_turn_settings: Option<PreviousTurnSettings>,
    /// Runtime accounting state for the active auto-compaction window.
    auto_compact_window: AutoCompactWindow,
    /// Startup prewarmed session prepared during session initialization.
    pub(crate) startup_prewarm: Option<SessionStartupPrewarmHandle>,
    /// Transport-only preconnect scheduled before MCP/tool initialization.
    pub(crate) startup_transport: Option<SessionStartupTransportHandle>,
    pub(crate) workflow_checkpoint: WorkflowCheckpointState,
    pending_initial_session_start_source: Option<codex_hooks::SessionStartSource>,
    pending_compact_session_starts: u64,
    permission_grants: PermissionGrants,
    next_turn_is_first: bool,
    pending_context_baseline: Option<ContextBaselineCandidate>,
    /// CLAUDE-S02: generations counted for the session's current typed worker
    /// attempt. A single slot, reset when the attempt changes, so nothing
    /// outlives the session and no entry remains for a finished attempt.
    periodic_partial_generations: Option<(codex_agent_task_store::AttemptId, u64)>,
}

impl SessionState {

    pub(crate) fn new_with_auto_compact_window_ids(
        session_configuration: SessionConfiguration,
        auto_compact_window_ids: AutoCompactWindowIds,
    ) -> Self {
        let history = ContextManager::new();
        Self {
            session_configuration,
            history,
            reasoning_effort_pin: None,
            rate_limits: HashMap::new(),
            active_rate_limit_id: None,
            account_only_rate_limits: None,
            rate_limit_account: None,
            latest_non_context_receipt: None,
            last_published_token_info: None,
            last_published_rate_limits: None,
            prompt_token_calibration: PromptTokenCalibration::default(),
            proactive_retirement_rent_by_call: HashMap::new(),
            additional_context: AdditionalContextStore::default(),
            previous_turn_settings: None,
            auto_compact_window: AutoCompactWindow::new_with_ids(auto_compact_window_ids),
            startup_prewarm: None,
            startup_transport: None,
            workflow_checkpoint: WorkflowCheckpointState::default(),
            pending_initial_session_start_source: None,
            pending_compact_session_starts: 0,
            permission_grants: PermissionGrants::default(),
            next_turn_is_first: true,
            pending_context_baseline: None,
            periodic_partial_generations: None,
        }
    }

    /// Count one completed model generation of `attempt` and return its count;
    /// a different attempt restarts the count from one.
    pub(crate) fn count_attempt_generation(
        &mut self,
        attempt: codex_agent_task_store::AttemptId,
    ) -> u64 {
        let count = match self.periodic_partial_generations {
            Some((counted, count)) if counted == attempt => count.saturating_add(1),
            _ => 1,
        };
        self.periodic_partial_generations = Some((attempt, count));
        count
    }

    // History helpers
    pub(crate) fn record_items<I>(&mut self, items: I, policy: TruncationPolicy)
    where
        I: IntoIterator,
        I::Item: std::ops::Deref<Target = ResponseItem>,
    {
        self.history.record_items(items, policy);
    }

    pub(crate) fn previous_turn_settings(&self) -> Option<PreviousTurnSettings> {
        self.previous_turn_settings.clone()
    }
    pub(crate) fn set_previous_turn_settings(
        &mut self,
        previous_turn_settings: Option<PreviousTurnSettings>,
    ) {
        self.previous_turn_settings = previous_turn_settings;
    }

    pub(crate) fn set_next_turn_is_first(&mut self, value: bool) {
        self.next_turn_is_first = value;
    }

    pub(crate) fn take_next_turn_is_first(&mut self) -> bool {
        let is_first_turn = self.next_turn_is_first;
        self.next_turn_is_first = false;
        is_first_turn
    }

    pub(crate) fn clone_history(&self) -> ContextManager {
        self.history.clone()
    }

    pub(crate) fn set_tool_history_state(&mut self, state: ToolHistoryState) {
        self.history.set_tool_history_state(state);
    }

    pub(crate) fn tool_history_state(&self) -> ToolHistoryState {
        self.history.tool_history_state()
    }

    pub(crate) fn tool_history_state_ref(&self) -> &ToolHistoryState {
        self.history.tool_history_state_ref()
    }

    pub(crate) fn apply_tool_history_mutation(
        &mut self,
        mutation: &crate::tool_history::ToolHistoryMutation,
    ) -> bool {
        self.history.apply_tool_history_mutation(mutation)
    }

    pub(crate) fn mark_tool_history_consumed_with_delta(
        &mut self,
        input: &[ResponseItem],
        provider_history: &[ResponseItem],
        generation: ModelGenerationId,
    ) -> (
        std::collections::BTreeSet<String>,
        std::collections::BTreeMap<String, crate::tool_history::RetiredFailurePin>,
    ) {
        self.history
            .mark_tool_history_consumed_with_delta(input, provider_history, generation)
    }

    pub(crate) fn replace_history(
        &mut self,
        items: Vec<ResponseItem>,
        reference_context_item: Option<TurnContextItem>,
    ) {
        self.additional_context.reconcile_history(&items);
        self.history.replace(items);
        // A staged receipt describes the discarded history. Compaction may
        // stage a fresh one below the same lock; rollback must not inherit it.
        self.clear_pending_context_baseline();
        self.reasoning_effort_pin = None;
        self.history
            .set_reference_context_item(reference_context_item);
        self.auto_compact_window.clear_prefill();
        // Compaction and rollback change the prompt composition. Ratios measured
        // against discarded history must not inflate the replacement checkpoint.
        self.prompt_token_calibration = PromptTokenCalibration::default();
        // The replacement already rewrote the prompt, so carrying restarts.
        self.proactive_retirement_rent_by_call.clear();
    }

    pub(crate) fn set_token_info(&mut self, info: Option<TokenUsageInfo>) {
        self.history.set_token_info(info);
    }

    pub(crate) fn set_reference_context_item(&mut self, item: Option<TurnContextItem>) {
        self.history.set_reference_context_item(item);
    }

    pub(crate) fn reference_context_item(&self) -> Option<TurnContextItem> {
        self.history.reference_context_item()
    }

    pub(crate) fn has_reference_context_item(&self) -> bool {
        self.history.has_reference_context_item()
    }

    pub(crate) fn stage_context_baseline(&mut self, candidate: ContextBaselineCandidate) {
        self.pending_context_baseline = Some(candidate);
    }

    pub(crate) fn pending_context_baseline(&self) -> Option<ContextBaselineCandidate> {
        self.pending_context_baseline.clone()
    }

    pub(crate) fn pending_context_baseline_ref(&self) -> Option<&ContextBaselineCandidate> {
        self.pending_context_baseline.as_ref()
    }

    pub(crate) fn pending_context_baseline_mut(&mut self) -> Option<&mut ContextBaselineCandidate> {
        self.pending_context_baseline.as_mut()
    }

    pub(crate) fn clear_pending_context_baseline(&mut self) {
        self.pending_context_baseline = None;
    }

    // Token/rate limit helpers
    pub(crate) fn update_token_info_from_usage(
        &mut self,
        usage: &TokenUsage,
        model_context_window: Option<i64>,
        sent_history: Option<crate::context_manager::SamplingHistoryExtent>,
    ) {
        self.history.update_token_info(usage, model_context_window, sent_history);
    }

    pub(crate) fn ensure_auto_compact_window_server_prefill_from_usage(
        &mut self,
        usage: &TokenUsage,
    ) {
        self.auto_compact_window
            .ensure_server_observed_prefill_from_usage(usage);
    }

    pub(crate) fn restore_auto_compact_window_prefill(&mut self, tokens: i64) {
        self.auto_compact_window.restore_server_observed_prefill(tokens);
    }

    pub(crate) fn set_auto_compact_window_estimated_prefill(&mut self, tokens: i64) {
        self.auto_compact_window.set_estimated_prefill(tokens);
    }

    pub(crate) fn auto_compact_window_snapshot(&self) -> AutoCompactWindowSnapshot {
        self.auto_compact_window.snapshot()
    }

    pub(crate) fn auto_compact_window_server_observed_prefill(&self) -> Option<i64> {
        self.auto_compact_window
            .server_observed_prefill_input_tokens()
    }

    pub(crate) fn auto_compact_window_number(&self) -> u64 {
        self.auto_compact_window.window_number()
    }

    pub(crate) fn auto_compact_window_ids(&self) -> AutoCompactWindowIds {
        self.auto_compact_window.ids()
    }

    pub(crate) fn restore_auto_compact_window(
        &mut self,
        window_number: u64,
        ids: AutoCompactWindowIds,
    ) {
        self.auto_compact_window.restore(window_number, ids);
    }


    pub(crate) fn next_auto_compact_window(&self) -> (u64, AutoCompactWindowIds) {
        self.auto_compact_window.clone().advance()
    }

    pub(crate) fn token_info(&self) -> Option<TokenUsageInfo> {
        self.history.token_info()
    }

    /// Call after charging the ledger, without changing the last metered
    /// conversation extent or reclassifying it as a local estimate.
    pub(crate) fn record_non_context_receipt(&mut self, usage: &TokenUsage) {
        self.latest_non_context_receipt = self.token_info().map(|info| NonContextReceipt {
            total_token_usage: info.total_token_usage,
            last_token_usage: info.last_token_usage,
            usage: usage.clone(),
        });
    }

    /// Publish the latest attempt, including an explicit gap, while history
    /// continues to account for the metered prefix and its unacknowledged tail.
    pub(crate) fn published_token_info(&self) -> Option<TokenUsageInfo> {
        let mut info = self.token_info()?;
        if let Some(receipt) = &self.latest_non_context_receipt
            && receipt.total_token_usage == info.total_token_usage
            && receipt.last_token_usage == info.last_token_usage
        {
            // Keep the conversation's context size independent of the receipt.
            if receipt.usage.known_total().is_some() {
                // Even without a prior conversation receipt, a metered
                // compactor or recovered request cannot supply its baseline.
                info.estimated_context_tokens = Some(info.context_tokens());
            }
            info.replace_last_usage_preserving_context(&receipt.usage);
        }
        Some(info)
    }

    /// The account that the latest turn request was sent with.
    pub(crate) fn rate_limit_account(&self) -> Option<&crate::responses_retry::AccountChangeIdentity> {
        self.rate_limit_account.as_ref()
    }

    /// Quota events do not advance the published usage snapshot. Keep quota
    /// refreshes across usage updates for the app server's per-listener fanout.
    pub(crate) fn repeats_published_token_count(&self, event: &TokenCountEvent) -> bool {
        event
            .info
            .as_ref()
            .is_none_or(|info| self.last_published_token_info.as_ref() == Some(info))
            && event
                .rate_limits
                .as_ref()
                .is_none_or(|limits| self.last_published_rate_limits.as_ref() == Some(limits))
    }

    pub(crate) fn record_published_token_count(&mut self, event: TokenCountEvent) {
        if let Some(info) = event.info {
            self.last_published_token_info = Some(info);
        }
        if let Some(limits) = event.rate_limits {
            self.last_published_rate_limits = Some(limits);
        }
    }

    pub(crate) fn set_token_usage_full(&mut self, context_window: i64) {
        self.history.set_token_usage_full(context_window);
    }

    pub(crate) fn set_session_startup_prewarm(
        &mut self,
        startup_prewarm: SessionStartupPrewarmHandle,
    ) {
        self.startup_prewarm = Some(startup_prewarm);
    }

    pub(crate) fn take_session_startup_prewarm(&mut self) -> Option<SessionStartupPrewarmHandle> {
        self.startup_prewarm.take()
    }

    pub(crate) fn set_session_startup_transport(
        &mut self,
        startup_transport: SessionStartupTransportHandle,
    ) {
        self.startup_transport = Some(startup_transport);
    }

    pub(crate) fn take_session_startup_transport(
        &mut self,
    ) -> Option<SessionStartupTransportHandle> {
        self.startup_transport.take()
    }

    // Adds connector IDs to the active set and returns the merged selection.
    // Returns the current connector selection tracked on session state.
    // Removes all currently tracked connector selections.
    pub(crate) fn queue_pending_session_start_source(
        &mut self,
        value: codex_hooks::SessionStartSource,
    ) {
        if matches!(value, codex_hooks::SessionStartSource::Compact) {
            // Compaction occurrences have no per-entry payload. Keep one
            // dispatch per commit without growing the queue or blocking history.
            self.pending_compact_session_starts += 1;
        } else {
            // Session initialization queues exactly one source before any
            // compaction can commit.
            self.pending_initial_session_start_source = Some(value);
        }
    }

    pub(crate) fn take_pending_session_start_source(
        &mut self,
    ) -> Option<codex_hooks::SessionStartSource> {
        if let Some(source) = self.pending_initial_session_start_source.take() {
            return Some(source);
        }
        if self.pending_compact_session_starts == 0 {
            return None;
        }
        self.pending_compact_session_starts -= 1;
        Some(codex_hooks::SessionStartSource::Compact)
    }

    pub(crate) fn record_granted_permissions(
        &mut self,
        approval_scope_id: &str,
        permissions: UriAdditionalPermissionProfile,
    ) {
        self.permission_grants.record(approval_scope_id, &permissions);
    }

    pub(crate) fn granted_permissions(
        &self,
        approval_scope_id: &str,
    ) -> Option<UriAdditionalPermissionProfile> {
        self.permission_grants.get(approval_scope_id)
    }
}
