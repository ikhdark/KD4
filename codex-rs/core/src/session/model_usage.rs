//! Session-side model usage accounting, prompt calibration and quota notifications.

mod beside_turn;

use super::Session;
use super::turn_context::TurnContext;
use crate::state::SessionState;
use crate::turn_timing::TurnTimingState;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SamplingAttemptUsageReceipt;
use codex_protocol::protocol::TokenCountEvent;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TokenUsageInfo;
use tracing::warn;

#[derive(Clone, Copy)]
pub(super) enum UsageSource {
    ProviderMetered,
    Inherited,
    LocalEstimate,
}

impl UsageSource {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::ProviderMetered => "provider_metered",
            Self::Inherited => "inherited",
            Self::LocalEstimate => "local_estimate",
        }
    }

    pub(super) fn from_wire(value: &str) -> Option<Self> {
        [Self::ProviderMetered, Self::Inherited, Self::LocalEstimate]
            .into_iter()
            .find(|source| source.as_str() == value)
    }
}

fn empty_usage_info(model_context_window: Option<i64>) -> TokenUsageInfo {
    TokenUsageInfo {
        total_token_usage: TokenUsage::empty_ledger(),
        last_token_usage: TokenUsage::default(),
        estimated_context_tokens: None,
        model_context_window,
    }
}

/// Commit consumption without rewriting the active conversation's metered prefix.
/// Only the latest dispatch can replace a separately published receipt. Older
/// recoveries and gaps must rebind that receipt to the updated cumulative total.
fn commit_non_context_usage(
    state: &mut SessionState,
    info: TokenUsageInfo,
    latest: Option<&TokenUsage>,
) {
    let previous = if latest.is_none() {
        state.published_token_info()
            .filter(|published| published.last_token_usage != info.last_token_usage)
            .map(|published| published.last_token_usage)
    } else {
        None
    };
    state.set_token_info(Some(info));
    if let Some(usage) = latest.or(previous.as_ref()) {
        state.record_non_context_receipt(usage);
    }
}

impl Session {
    pub(crate) async fn total_token_usage(&self) -> Option<TokenUsage> {
        let state = self.state.lock().await;
        state.token_info().map(|info| info.total_token_usage)
    }

    /// Returns the complete token usage snapshot currently cached for this session.
    ///
    /// Resume and fork reconstruction seed this state from the last persisted rollout
    /// `TokenCount` event. Callers that need to replay restored usage to a client
    /// should use this accessor instead of `total_token_usage`, because the app-server
    /// notification includes both total and last-turn usage.
    pub(crate) async fn token_usage_info(&self) -> Option<TokenUsageInfo> {
        let state = self.state.lock().await;
        state.published_token_info()
    }

    pub(crate) async fn record_failed_attempt_usage(
        &self,
        turn_context: &TurnContext,
        token_usage: Option<&TokenUsage>,
        identity: Option<&crate::client_common::ResponseAttemptIdentity>,
    ) -> CodexResult<()> {
        self.record_and_publish_non_context_usage(turn_context, token_usage, identity)
            .await
    }

    pub(crate) async fn calibrated_prompt_tokens(
        &self,
        turn_context: &TurnContext,
        local: i64,
    ) -> i64 {
        self.state.lock().await.prompt_token_calibration.estimate(
            &turn_context.model_info.slug,
            local,
        )
    }

    pub(crate) async fn record_token_usage_info(
        &self,
        turn_context: &TurnContext,
        token_usage: Option<&TokenUsage>,
        identity: Option<&crate::client_common::ResponseAttemptIdentity>,
        sent_history: Option<crate::context_manager::SamplingHistoryExtent>,
    ) -> CodexResult<()> {
        self.record_token_usage_with_context(turn_context, token_usage, true, identity, sent_history)
            .await
    }

    pub(crate) async fn record_compaction_token_usage(
        &self,
        turn_context: &TurnContext,
        token_usage: Option<&TokenUsage>,
        identity: Option<&crate::client_common::ResponseAttemptIdentity>,
    ) -> CodexResult<()> {
        self.record_and_publish_non_context_usage(turn_context, token_usage, identity)
            .await
    }

    // Failed attempts and compactions publish immediately; successful sampling
    // waits for pending tools before publishing its usage.
    async fn record_and_publish_non_context_usage(
        &self,
        turn_context: &TurnContext,
        token_usage: Option<&TokenUsage>,
        identity: Option<&crate::client_common::ResponseAttemptIdentity>,
    ) -> CodexResult<()> {
        let result = self
            .record_token_usage_with_context(turn_context, token_usage, false, identity, None)
            .await;
        self.send_token_count_with_attempt(turn_context, identity.zip(token_usage))
            .await;
        result
    }

    fn record_task_model_usage(&self, turn_context: &TurnContext, usage: &TokenUsage, calls: u64) {
        self.services
            .agent_control
            .task_coordinator()
            .record_task_usage_for_turn(
                self.thread_id,
                turn_context,
                crate::agent::task_metrics::TokenClassTotals::from_usage(usage),
                calls,
            );
    }

    /// Settle what the requests behind one timing still owe: every observed
    /// receipt, and an explicit gap for a dispatch without one. The timing
    /// remembers what was settled, so repeating this counts nothing twice.
    pub(crate) async fn settle_request_usage(
        &self,
        turn_context: &TurnContext,
        timing: &TurnTimingState,
    ) -> bool {
        // A request that ran beside the turn is never its latest dispatch.
        let own = std::ptr::eq(timing, turn_context.turn_timing_state.as_ref());
        let recovered = self.settle_observed_model_usage(turn_context, timing, own).await;
        let unaccounted = timing.unaccounted_model_request_count();
        if unaccounted != 0 {
            let replace_last = own && !timing.latest_dispatched_model_usage_observed();
            self.record_missing_model_usage(turn_context, timing, unaccounted, replace_last).await;
        }
        unaccounted != 0 || recovered != 0
    }

    async fn settle_observed_model_usage(
        &self,
        turn_context: &TurnContext,
        timing: &TurnTimingState,
        own: bool,
    ) -> u64 {
        let mut state = self.state.lock().await;
        let receipts = timing.claim_unsettled_model_usage();
        let count = receipts.len() as u64;
        if count == 0 { return 0; }
        let mut info = state.token_info()
            .unwrap_or_else(|| empty_usage_info(turn_context.model_context_window()));
        let mut latest = None;
        for (usage, is_latest) in &receipts {
            if own && *is_latest {
                latest = Some(usage);
            }
            turn_context.record_current_turn_usage(usage);
            info.total_token_usage.add_assign(usage);
            self.record_task_model_usage(turn_context, usage, 1);
        }
        // There is no await between claiming receipts and committing totals.
        commit_non_context_usage(&mut state, info, latest);
        timing.mark_model_responses_accounted(count);
        count
    }

    async fn record_missing_model_usage(
        &self,
        turn_context: &TurnContext,
        timing: &TurnTimingState,
        count: u64,
        replace_last: bool,
    ) {
        if count == 0 {
            return;
        }
        let mut missing = TokenUsage::missing_receipt();
        missing.coverage = Some(codex_protocol::protocol::TokenUsageCoverage {
            receipts: count,
            reported_receipts: Some(0),
            ..Default::default()
        });
        {
            // Cancellation while waiting for state must leave every ledger untouched:
            // terminal settlement will still count the unaccounted dispatch.
            let mut state = self.state.lock().await;
            turn_context.record_current_turn_usage(&missing);
            let mut info = state.token_info()
                .unwrap_or_else(|| empty_usage_info(turn_context.model_context_window()));
            info.total_token_usage.add_assign(&missing);
            commit_non_context_usage(&mut state, info, replace_last.then_some(&missing));
        }
        self.record_task_model_usage(turn_context, &missing, count);
        timing.mark_model_responses_accounted(count);
    }

    /// Persist observed receipts left behind by interrupted delivery, without
    /// repeating live notifications or replaying session accounting.
    pub(crate) async fn persist_unpublished_sampling_receipts(&self, timing: &TurnTimingState) {
        for receipt in timing.unpublished_sampling_receipts() {
            let event = TokenCountEvent {
                usage_source: Some(UsageSource::ProviderMetered.as_str().to_owned()),
                info: None,
                rate_limits: None,
                sampling_attempt: Some(receipt.clone()),
            };
            let item = codex_protocol::protocol::RolloutItem::EventMsg(EventMsg::TokenCount(event));
            if let Err(error) = self.persist_rollout_items_ordered(&[item]).await {
                warn!(%error, "failed to append recovered sampling receipt");
                break;
            }
            timing.note_sampling_receipt_published(&receipt);
        }
    }

    /// Names every dispatched attempt that ended without a provider usage
    /// receipt, with the local estimate of the prompt it sent. The provider
    /// reports usage only when a response completes, so these are estimates.
    pub(crate) async fn record_unreported_model_usage(
        &self,
        turn_context: &TurnContext,
        timing: &TurnTimingState,
    ) {
        for (sampling_request_id, physical_attempt_id, local, response_created) in
            timing.take_unreported_model_attempts()
        {
            let calibrated = match local {
                Some(local) => Some(self.calibrated_prompt_tokens(turn_context, local as i64).await),
                None => None,
            };
            self.record_diagnostic("unreported_model_usage", serde_json::json!({
                "turn_id": turn_context.sub_id,
                "sampling_request_id": sampling_request_id,
                "physical_attempt_id": physical_attempt_id,
                "response_created": response_created,
                "local_input_estimate": local,
                "calibrated_input_estimate": calibrated,
            })).await;
        }
    }

    async fn record_token_usage_with_context(
        &self,
        turn_context: &TurnContext,
        token_usage: Option<&TokenUsage>,
        update_context: bool,
        attempt_identity: Option<&crate::client_common::ResponseAttemptIdentity>,
        sent_history: Option<crate::context_manager::SamplingHistoryExtent>,
    ) -> CodexResult<()> {
        if let Some(token_usage) = token_usage {
            // Release the timing lock before acquiring session state.
            let prepared_basis = turn_context.extension_data
                .get::<crate::client_common::PromptCalibrationBasis>();
            let valid_anchor = token_usage.known_total().is_some();
            let calibration = prepared_basis.as_ref().filter(|_| valid_anchor).and_then(|basis| {
                turn_context.turn_timing_state.prompt_token_calibration_with_estimator(
                    &turn_context.model_info.slug, token_usage, basis.local_tokens,
                )
            });
            let token_info = {
                let mut state = self.state.lock().await;
                // Claim only after acquiring the accounting owner lock.
                if !turn_context
                    .turn_timing_state
                    .claim_current_model_usage(token_usage, attempt_identity)
                {
                    return Ok(());
                }
                turn_context.record_current_turn_usage(token_usage);
                if update_context {
                    if !valid_anchor {
                        state.prompt_token_calibration = Default::default();
                    } else if let Some(basis) = turn_context
                        .extension_data
                        .get::<crate::client_common::PromptCalibrationBasis>()
                    {
                        state.prompt_token_calibration.observe_prompt(
                            &turn_context.model_info.slug,
                            basis.as_ref().clone(),
                            calibration.map(|(_, measured)| measured),
                            token_usage.known_input().map(|tokens| tokens as u64),
                        );
                    } else {
                        state.prompt_token_calibration.observe(
                            &turn_context.model_info.slug,
                            calibration,
                        );
                    }
                    state.update_token_info_from_usage(
                        token_usage,
                        turn_context.model_context_window(),
                        sent_history,
                    );
                    if !valid_anchor
                        && let Some(estimated) = state
                            .history
                            .estimate_prepared_token_count_with_base_instructions(
                                &turn_context.model_info.input_modalities,
                                &turn_context.base_instructions,
                            )
                        && let Some(mut info) = state.token_info()
                    {
                        info.estimated_context_tokens = Some(estimated.max(0));
                        state.set_token_info(Some(info));
                    }
                    if valid_anchor && token_usage.known_input().is_some()
                        && matches!(
                            turn_context.config.model_auto_compact_token_limit_scope,
                            AutoCompactTokenLimitScope::BodyAfterPrefix
                        )
                    {
                        state.ensure_auto_compact_window_server_prefill_from_usage(token_usage);
                    }
                } else {
                    let mut info = state.token_info()
                        .unwrap_or_else(|| empty_usage_info(turn_context.model_context_window()));
                    info.total_token_usage.add_assign(token_usage);
                    commit_non_context_usage(&mut state, info, Some(token_usage));
                }
                state.published_token_info()
            };
            // Settle counts before extension callbacks can suspend or be cancelled.
            self.record_task_model_usage(turn_context, token_usage, 1);
            turn_context
                .turn_timing_state
                .mark_model_responses_accounted(1);
            if let Some(token_info) = token_info.as_ref() {
                for contributor in self.services.extensions.token_usage_contributors() {
                    contributor
                        .on_token_usage(
                            &self.services.session_extension_data,
                            &self.services.thread_extension_data,
                            turn_context.extension_data.as_ref(),
                            token_info,
                        )
                        .await;
                }
            }
        } else {
            self.record_missing_model_usage(turn_context, &turn_context.turn_timing_state, 1, true).await;
            if update_context {
                // Successful generation can lack usable provider accounting. Keep
                // budget protection using the existing prepared-history estimate.
                self.state.lock().await.prompt_token_calibration.observe(
                    &turn_context.model_info.slug,
                    None,
                );
                self.recompute_token_usage(turn_context).await;
            }
        }
        if update_context && token_usage.is_some_and(|usage| usage.known_total().is_none()) {
            self.recompute_token_usage(turn_context).await;
        }
        self.checkpoint_worker_progress(turn_context, update_context).await;
        Ok(())
    }

    pub(crate) async fn recompute_token_usage(&self, turn_context: &TurnContext) {
        if let Some(event) = self.recompute_token_usage_state(turn_context).await {
            self.send_token_count(turn_context, event).await;
        }
    }

    /// Update all token state and capture its notification before releasing admission.
    pub(super) async fn recompute_token_usage_state(
        &self,
        turn_context: &TurnContext,
    ) -> Option<TokenCountEvent> {
        let history = self.state.lock().await.history.clone();
        let base_instructions = &turn_context.base_instructions;
        let estimated_total_tokens = history.estimate_prepared_token_count_with_base_instructions(
            &turn_context.model_info.input_modalities,
            base_instructions,
        )?;
        {
            let mut state = self.state.lock().await;
            let mut info = state.token_info().unwrap_or_else(|| empty_usage_info(None));

            // This notification describes the captured snapshot. Budget readers
            // prepare the current history whenever a local override is present,
            // so concurrent appends cannot disappear behind a newer model anchor.
            info.estimated_context_tokens = Some(estimated_total_tokens.max(0));

            info.model_context_window = turn_context.model_context_window();

            state.set_token_info(Some(info));
        }
        self.set_auto_compact_window_estimated_prefill_for_scope(
            turn_context,
            estimated_total_tokens,
        )
        .await;
        let info = self.state.lock().await.published_token_info();
        Some(TokenCountEvent {
            usage_source: Some(UsageSource::LocalEstimate.as_str().to_owned()),
            info,
            rate_limits: None,
            sampling_attempt: None,
        })
    }

    /// The account that the turn's latest request was sent with.
    pub(crate) async fn latest_dispatched_account(
        &self,
    ) -> Option<crate::responses_retry::AccountChangeIdentity> {
        self.state.lock().await.rate_limit_account().cloned()
    }

    pub(crate) async fn send_token_count_event(&self, turn_context: &TurnContext) {
        self.send_token_count_with_attempt(turn_context, None).await;
    }

    pub(super) async fn send_token_count_with_attempt(
        &self,
        turn_context: &TurnContext,
        receipt: Option<(&crate::client_common::ResponseAttemptIdentity, &TokenUsage)>,
    ) {
        let sampling_attempt = receipt.map(|(identity, usage)| SamplingAttemptUsageReceipt {
            sampling_request_id: identity.sampling_request_id.clone(),
            physical_attempt_id: identity.physical_attempt_id.clone(),
            usage: usage.clone(),
        });
        let mut info = self.state.lock().await.published_token_info();
        if let Some(info) = info.as_mut() {
            // Settings can change without a new usage receipt. Advertise the
            // active model's capacity, including an explicitly unknown value.
            info.model_context_window = turn_context.model_context_window();
        }
        self.send_token_count(turn_context, TokenCountEvent {
            usage_source: sampling_attempt.as_ref().map(|_| UsageSource::ProviderMetered.as_str().to_owned()),
            info,
            rate_limits: None,
            sampling_attempt,
        }).await;
    }

    /// Usage and quota are independently produced. Publish changed usage even
    /// if a quota event intervened, and never attach stale usage to fresh quota.
    pub(super) async fn send_token_count(&self, turn_context: &TurnContext, event: TokenCountEvent) {
        if event.sampling_attempt.is_none()
            && self.state.lock().await.repeats_published_token_count(&event)
        {
            return;
        }
        let published = event.clone();
        self.send_event(turn_context, EventMsg::TokenCount(event)).await;
        // Record only after dispatch, so a cancelled send cannot suppress a
        // later identical publication.
        self.state.lock().await.record_published_token_count(published);
    }

    pub(crate) async fn set_total_tokens_full(&self, turn_context: &TurnContext) {
        if let Some(context_window) = turn_context.model_context_window() {
            let mut state = self.state.lock().await;
            state.set_token_usage_full(context_window);
        }
        self.send_token_count_event(turn_context).await;
    }
}
