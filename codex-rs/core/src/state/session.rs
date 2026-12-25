//! Session-wide mutable state.

use codex_protocol::models::ResponseItem;
use codex_protocol::request_permissions::UriAdditionalPermissionProfile;
use std::collections::HashMap;
use std::collections::VecDeque;

use super::AdditionalContextStore;
use super::auto_compact_window::AutoCompactWindow;
use super::auto_compact_window::AutoCompactWindowIds;
use super::auto_compact_window::AutoCompactWindowSnapshot;
use super::permission_grants::PermissionGrants;
use crate::context::world_state::WorldStateSnapshot;
use crate::context_manager::ContextManager;
use crate::session::PreviousTurnSettings;
use crate::session::session::SessionConfiguration;
use crate::session::workflow_checkpoint::WorkflowCheckpointState;
use crate::session_startup_prewarm::SessionStartupPrewarmHandle;
use crate::session_startup_prewarm::SessionStartupTransportHandle;
use crate::tool_history::ModelGenerationId;
use crate::tool_history::ToolHistoryState;
use codex_model_client::client_common::ResponseAttemptIdentity;
use codex_protocol::protocol::ContextFragmentDigest;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::TokenCountEvent;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TokenUsageInfo;
use codex_protocol::protocol::TurnContextItem;
use codex_protocol::protocol::WorldStateItem;
use codex_utils_output_truncation::TruncationPolicy;

#[derive(Clone)]
pub(crate) struct ContextBaselineCandidate {
    pub(crate) turn_context_item: TurnContextItem,
    pub(crate) world_state_snapshot: WorldStateSnapshot,
    pub(crate) world_state_item: Option<WorldStateItem>,
    pub(crate) fragment_digests: Vec<ContextFragmentDigest>,
    bound_attempt: Option<ResponseAttemptIdentity>,
}

impl ContextBaselineCandidate {
    pub(crate) fn full(
        turn_context_item: TurnContextItem,
        world_state_snapshot: WorldStateSnapshot,
        fragment_digests: Vec<ContextFragmentDigest>,
    ) -> Self {
        let world_state_item = Some(WorldStateItem::full(world_state_snapshot.clone().into_value()));
        Self::unbound(turn_context_item, world_state_snapshot, world_state_item, fragment_digests)
    }

    pub(crate) fn delta(
        turn_context_item: TurnContextItem,
        world_state_snapshot: WorldStateSnapshot,
        world_state_item: Option<WorldStateItem>,
        staged_world_state: Option<&WorldStateSnapshot>,
        fragment_digests: Vec<ContextFragmentDigest>,
    ) -> Self {
        // A delta against a staged snapshot cannot be replayed against the last
        // accepted snapshot. Persist the complete latest receipt on acceptance.
        if staged_world_state.is_some() {
            return Self::full(turn_context_item, world_state_snapshot, fragment_digests);
        }
        Self::unbound(turn_context_item, world_state_snapshot, world_state_item, fragment_digests)
    }

    fn unbound(
        turn_context_item: TurnContextItem,
        world_state_snapshot: WorldStateSnapshot,
        world_state_item: Option<WorldStateItem>,
        fragment_digests: Vec<ContextFragmentDigest>,
    ) -> Self {
        Self {
            turn_context_item,
            world_state_snapshot,
            world_state_item,
            fragment_digests,
            bound_attempt: None,
        }
    }

    pub(crate) fn bind(&mut self, sampling_request_id: &str, physical_attempt_id: &str) {
        self.bound_attempt = Some(ResponseAttemptIdentity {
            sampling_request_id: sampling_request_id.to_owned(),
            physical_attempt_id: physical_attempt_id.to_owned(),
        });
    }

    pub(crate) fn is_bound_to(&self, sampling_request_id: &str, physical_attempt_id: &str) -> bool {
        self.bound_attempt.as_ref().is_some_and(|bound| {
            bound.sampling_request_id == sampling_request_id
                && bound.physical_attempt_id == physical_attempt_id
        })
    }
}

/// Ephemeral calibration: resume starts with the local estimator until a fresh
/// completed request supplies a matching provider measurement. The largest of
/// four recent ratios avoids reacting optimistically to one cheap prompt.
#[derive(Clone, Default)]
pub(crate) struct PromptTokenCalibration {
    basis: Option<String>,
    samples: VecDeque<(u64, u64)>,
    covered_prompt: Option<crate::client_common::PromptCalibrationBasis>,
    observed_input_tokens: Option<i64>,
}

impl PromptTokenCalibration {
    pub(crate) fn observe_prompt(
        &mut self,
        model: &str,
        prompt: crate::client_common::PromptCalibrationBasis,
        measured: Option<u64>,
        observed_input: Option<u64>,
    ) {
        if self
            .covered_prompt
            .as_ref()
            .is_none_or(|previous| !prompt.extends(previous))
        {
            self.samples.clear();
        }
        self.observe(
            model,
            measured.map(|measured| (prompt.local_tokens.max(0) as u64, measured)),
        );
        self.observed_input_tokens =
            observed_input.map(|tokens| i64::try_from(tokens).unwrap_or(i64::MAX));
        self.covered_prompt = Some(prompt);
    }

    pub(crate) fn has_measured_prefix(&self, model: &str) -> bool {
        self.basis.as_deref() == Some(model)
            && !self.samples.is_empty()
            && self.covered_prompt.is_some()
    }

    /// The pending planner may replace its scalar estimate only if every
    /// eligible representation has a measured prefix for this model.
    pub(crate) fn estimate_bound_prompt(
        &self,
        model: &str,
        prompt: &crate::client_common::PromptCalibrationBasis,
    ) -> Option<i64> {
        if !self.has_measured_prefix(model) {
            return None;
        }
        self.estimate_extension(model, prompt)
    }

    pub(crate) fn estimate_prompt(
        &self,
        model: &str,
        prompt: &crate::client_common::PromptCalibrationBasis,
    ) -> i64 {
        self.estimate_extension(model, prompt).unwrap_or(prompt.local_tokens)
    }

    fn estimate_extension(
        &self,
        model: &str,
        prompt: &crate::client_common::PromptCalibrationBasis,
    ) -> Option<i64> {
        let previous = self.covered_prompt.as_ref().filter(|previous| prompt.extends(previous))?;
        // Only the observed prefix is calibrated. Newly appended content has
        // independent cost, and changed schemas/projections cannot reuse it.
        let observed = self
            .basis
            .as_deref()
            .filter(|basis| *basis == model)
            .and(self.observed_input_tokens)
            .unwrap_or(0);
        Some(self.estimate_ratio(model, previous.local_tokens)
            .max(observed)
            .saturating_add(
                prompt
                    .local_tokens
                    .saturating_sub(previous.local_tokens)
                    .max(0),
            ))
    }

    pub(crate) fn observe(&mut self, model: &str, sample: Option<(u64, u64)>) {
        if self.basis.as_deref() != Some(model) {
            self.samples.clear();
            self.covered_prompt = None;
            self.observed_input_tokens = None;
            self.basis = Some(model.to_owned());
        }
        let Some((local, measured)) = sample.filter(|(local, measured)| {
            *local > 0 && *local <= i64::MAX as u64 && *measured > 0 && *measured <= i64::MAX as u64
        }) else {
            self.samples.clear();
            return;
        };
        self.samples.push_back((local, measured));
        if self.samples.len() > 4 {
            self.samples.pop_front();
        }
    }

    pub(crate) fn estimate(&self, model: &str, local: i64) -> i64 {
        // A bare scalar has no representation identity. Only prepared prompts
        // can reuse production calibration, including downward calibration.
        if self.covered_prompt.is_some() {
            return local;
        }
        self.estimate_ratio(model, local)
    }

    fn estimate_ratio(&self, model: &str, local: i64) -> i64 {
        if self.basis.as_deref() != Some(model) {
            return local;
        }
        let Some(&(denominator, numerator)) = self.samples.iter().max_by(|(al, ap), (bl, bp)| {
            (u128::from(*ap) * u128::from(*bl)).cmp(&(u128::from(*bp) * u128::from(*al)))
        }) else {
            return local;
        };
        let adjusted =
            (local.max(0) as u128 * u128::from(numerator)).div_ceil(u128::from(denominator));
        i64::try_from(adjusted).unwrap_or(i64::MAX)
    }
}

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
    rate_limits: HashMap<String, RateLimitSnapshot>,
    active_rate_limit_id: Option<String>,
    account_only_rate_limits: Option<RateLimitSnapshot>,
    rate_limit_account: Option<crate::responses_retry::AccountChangeIdentity>,
    /// Latest receipt independent of the active history; see `published_token_info`.
    latest_non_context_receipt: Option<NonContextReceipt>,
    /// Usage and rate limits carried by the last published `TokenCount`.
    last_published_token_info: Option<TokenUsageInfo>,
    last_published_rate_limits: Option<RateLimitSnapshot>,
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

    pub(crate) fn bind_rate_limit_account(
        &mut self,
        account: Option<crate::responses_retry::AccountChangeIdentity>,
    ) -> bool {
        if self.rate_limit_account == account {
            return false;
        }
        self.rate_limits.clear();
        self.active_rate_limit_id = None;
        self.account_only_rate_limits = None;
        self.last_published_rate_limits = None;
        self.rate_limit_account = account;
        true
    }

    pub(crate) fn active_rate_limit_credits(
        &self,
    ) -> Option<&codex_protocol::protocol::CreditsSnapshot> {
        self.active_rate_limits()?.credits.as_ref()
    }

    pub(crate) fn set_rate_limits(&mut self, mut snapshot: RateLimitSnapshot) {
        // A provider update with untrusted bucket identity can still carry
        // account data. Update credits without selecting an unrelated bucket.
        let account_only = snapshot.limit_id.is_none()
            && snapshot.limit_name.is_none()
            && snapshot.primary.is_none()
            && snapshot.secondary.is_none()
            && snapshot.individual_limit.is_none()
            && snapshot.spend_control_reached.is_none()
            && snapshot.rate_limit_reached_type.is_none()
            && (snapshot.credits.is_some() || snapshot.plan_type.is_some());
        // Classify the original event before inheriting account-wide fields.
        snapshot.credits = snapshot.credits.or_else(|| self.active_rate_limit_credits().cloned());
        snapshot.plan_type = snapshot.plan_type.or_else(|| self.active_rate_limits()?.plan_type);
        for prior in self.rate_limits.values_mut() {
            prior.credits = snapshot.credits.clone();
            prior.plan_type = snapshot.plan_type;
        }
        if account_only {
            self.account_only_rate_limits = Some(snapshot);
            return;
        }
        let limit_id = snapshot.limit_id.as_deref().map(str::trim)
            .filter(|id| !id.is_empty()).unwrap_or("codex").to_ascii_lowercase().replace('-', "_");
        snapshot.limit_id = Some(limit_id.clone());
        let snapshot = merge_rate_limit_fields(self.rate_limits.get(&limit_id), snapshot);
        self.rate_limits.insert(limit_id.clone(), snapshot);
        self.active_rate_limit_id = Some(limit_id);
    }

    pub(crate) fn active_rate_limits(&self) -> Option<&RateLimitSnapshot> {
        self.active_rate_limit_id.as_ref()
            .and_then(|id| self.rate_limits.get(id))
            .or(self.account_only_rate_limits.as_ref())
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

// Account fields and the default bucket ID are resolved before the bucket-specific merge.
fn merge_rate_limit_fields(
    previous: Option<&RateLimitSnapshot>,
    mut snapshot: RateLimitSnapshot,
) -> RateLimitSnapshot {
    // Missing optional windows do not revoke an independently reported window.
    if let Some(prior) = previous.filter(|prior| prior.limit_id == snapshot.limit_id) {
        if snapshot.primary.is_none() {
            snapshot.primary = prior.primary.clone();
        }
        if snapshot.secondary.is_none() {
            snapshot.secondary = prior.secondary.clone();
        }
    }
    if snapshot.individual_limit.is_none() {
        snapshot.individual_limit = previous.and_then(|prior| prior.individual_limit.clone());
    }

    if snapshot.spend_control_reached.is_none() {
        snapshot.spend_control_reached = previous.and_then(|prior| prior.spend_control_reached);
    }
    if snapshot.plan_type.is_none() {
        snapshot.plan_type = previous.and_then(|prior| prior.plan_type);
    }
    snapshot
}

