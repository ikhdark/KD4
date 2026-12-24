use std::collections::BTreeMap;
use std::collections::BTreeSet;

use codex_protocol::protocol::SamplingAttemptUsageReceipt;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TurnTimingAttemptKind;
use codex_protocol::protocol::TurnTimingProviderTokenUsage;

use super::{
    ArchiveEvent, ArchiveProducer, ModelAttemptUsage, ModelRequestTiming, NANOS_PER_MILLISECOND,
    TurnTimingState,
};

type ModelUsageIdentity = (String, String);

#[derive(Default)]
pub(super) struct ModelUsageReceipts {
    seen: BTreeSet<ModelUsageIdentity>,
    pending: BTreeMap<ModelUsageIdentity, TokenUsage>,
    // Accounting can finish before publication (extension hooks, tool waits
    // or cancellation). Keep delivery debt separate from billable work.
    unpublished: BTreeMap<ModelUsageIdentity, TokenUsage>,
    /// Attempts already handed out as unreported, so each is named once.
    unreported: BTreeSet<ModelUsageIdentity>,
    // Optional timing detail can roll over before terminal settlement. Keep
    // only the identity, estimate and provider acknowledgement still owed.
    evicted_unreported: BTreeMap<ModelUsageIdentity, (Option<u64>, bool)>,
}

impl ModelUsageReceipts {
    pub(super) fn retain_evicted_attempt(&mut self, request: &ModelRequestTiming, attempt: &str) {
        let Some(sampling) = &request.sampling_request_id else { return; };
        let identity = (sampling.clone(), attempt.to_owned());
        if !request.proven_unsent_attempt_ids.contains(attempt)
            && !self.seen.contains(&identity) && !self.unreported.contains(&identity)
        {
            self.evicted_unreported.insert(identity, request.unreported_details(attempt));
        }
    }

    pub(super) fn acknowledge_evicted_attempt(&mut self, attempt: &str) {
        if let Some((_, (_, created))) = self.evicted_unreported.iter_mut()
            .find(|((_, id), _)| id == attempt)
        {
            *created = true;
        }
    }

    fn record(&mut self, identity: ModelUsageIdentity, usage: &TokenUsage) -> bool {
        if !self.seen.insert(identity.clone()) {
            return false;
        }
        self.evicted_unreported.remove(&identity);
        self.unpublished.insert(identity.clone(), usage.clone());
        self.pending.insert(identity, usage.clone());
        true
    }

    fn claim(&mut self, identity: ModelUsageIdentity, usage: &TokenUsage) -> bool {
        if self.seen.insert(identity.clone()) {
            self.evicted_unreported.remove(&identity);
            self.unpublished.insert(identity, usage.clone());
            return true;
        }
        if self.pending.get(&identity) != Some(usage) {
            return false;
        }
        self.pending.remove(&identity);
        true
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) enum CreditBalanceWindow {
    #[default]
    Unbound,
    Account {
        start: Option<f64>,
        end: Option<f64>,
    },
    Incomparable,
}

fn observed_credit_balance(
    credits: Option<&codex_protocol::protocol::CreditsSnapshot>,
) -> Option<f64> {
    credits
        .filter(|credits| !credits.unlimited)?
        .balance
        .as_deref()?
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
}

/// Balances arrive as decimal strings but are held as `f64`; a raw difference
/// prints binary noise ("0.20000000000000107"). Nine decimals keep any real
/// credit amount and drop that noise.
pub(super) fn credit_delta_text(delta: f64) -> String {
    let text = format!("{delta:.9}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() || text == "-0" {
        "0".to_string()
    } else {
        text.to_string()
    }
}

impl ModelRequestTiming {
    fn unreported_details(&self, attempt: &str) -> (Option<u64>, bool) {
        let estimate = self.request_token_categories.as_ref().map(|tokens| tokens.local_input_estimate);
        let created = self.response_id_by_attempt.contains_key(attempt)
            || self.retry_source_response_created_ids.contains(attempt);
        (estimate, created)
    }
}

impl TurnTimingState {
    pub fn bind_credit_balance_scope(
        &self,
        account_known: bool,
        account_changed: bool,
        baseline: Option<&codex_protocol::protocol::CreditsSnapshot>,
    ) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            return;
        }
        match state.credit_balance {
            CreditBalanceWindow::Unbound if account_known => {
                state.credit_balance = CreditBalanceWindow::Account {
                    start: observed_credit_balance(baseline),
                    end: None,
                };
            }
            CreditBalanceWindow::Account { .. } if !account_known || account_changed => {
                state.credit_balance = CreditBalanceWindow::Incomparable;
            }
            _ => {}
        }
    }

    pub fn record_provider_quota_windows(
        &self,
        snapshot: &codex_protocol::protocol::RateLimitSnapshot,
    ) {
        let sample = self.clock.sample();
        let mut state = self.state();
        if state.completed_snapshot.is_none()
            && let Some(elapsed_ns) = state.elapsed_since_start(sample.time.monotonic_ns)
            && let Ok(elapsed_ms) = u64::try_from(elapsed_ns / NANOS_PER_MILLISECOND)
        {
            state.measurements.provider_quota_windows(elapsed_ms, snapshot);
        }
    }

    pub fn observe_credits(&self, credits: Option<&codex_protocol::protocol::CreditsSnapshot>) {
        let Some(balance) = observed_credit_balance(credits) else {
            return;
        };
        let mut state = self.state();
        if state.completed_snapshot.is_none()
            && let CreditBalanceWindow::Account { start, end } = &mut state.credit_balance
        {
            if start.is_none() {
                *start = Some(balance);
            } else {
                *end = Some(balance);
            }
        }
    }

    pub fn record_generation_token_usage(&self, usage: Option<&TokenUsage>) {
        let Some(usage) = usage else {
            return;
        };
        let mut state = self.state();
        let Some(generation_index) = state.current_generation_index else {
            return;
        };
        if let Some(request) = state
            .model_requests
            .iter_mut()
            .rev()
            .find(|request| request.generation_index == generation_index)
            && request.token_usage_by_attempt.is_empty()
        {
            // Compatibility for paths without a transport-owned receipt.
            // A generation-relative callback cannot name a physical attempt.
            request.set_compatibility_token_usage(usage);
        }
    }

    /// Provider observation is independent of delivery to the generation's
    /// consumer. Match the dispatch identity, never the current generation.
    pub fn record_model_attempt_token_usage(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
        usage: &TokenUsage,
    ) {
        let mut archive = ArchiveProducer::default();
        let mut state = self.state();
        let identity = (sampling_request_id.to_owned(), physical_attempt_id.to_owned());
        let novel = self.model_usage_receipts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record(identity, usage);
        let provider_usage = usage;
        let usage = ModelAttemptUsage {
            receipt: TurnTimingProviderTokenUsage::from(usage),
            output_tokens: u64::try_from(usage.output_tokens.max(0)).unwrap_or(u64::MAX),
        };
        let update = |request: &mut ModelRequestTiming| {
            if let std::collections::btree_map::Entry::Vacant(entry) =
                request.token_usage_by_attempt.entry(physical_attempt_id.to_owned())
            {
                entry.insert(usage.clone());
                let latest = request.physical_attempt_ids.iter().rev()
                    .find(|id| request.token_usage_by_attempt.contains_key(*id));
                if latest.is_some_and(|id| id == physical_attempt_id) {
                    request.token_usage_physical_attempt_id = Some(physical_attempt_id.to_owned());
                    request.reasoning_output_tokens = usage.receipt.reasoning_tokens;
                    request.output_tokens = usage.output_tokens;
                    request.token_usage = Some(usage.receipt.clone());
                }
                return true;
            }
            false
        };
        let matches = |request: &ModelRequestTiming| request.has_attempt(sampling_request_id, physical_attempt_id);
        if let Some(request) = state.model_requests.iter_mut().find(|request| matches(request)) {
            update(request);
        }
        state.measurements.record_attempt_usage(sampling_request_id, physical_attempt_id, provider_usage);
        if novel && state.measurements.attempt_may_have_spilled(physical_attempt_id) {
            state.archive_model_record(&mut archive, || ArchiveEvent::ModelAttemptUsage {
                sampling_request_id: sampling_request_id.to_owned(),
                physical_attempt_id: physical_attempt_id.to_owned(),
                usage: provider_usage.clone(),
            });
        }
        let late = if let Some(snapshot) = state.completed_snapshot.as_mut() {
            let updated = snapshot.profile.model_requests.iter_mut().find(|request| matches(request))
                .is_some_and(update);
            snapshot.profile.measurements.record_attempt_usage(
                sampling_request_id, physical_attempt_id, provider_usage,
            );
            novel || updated
        } else {
            false
        };
        drop(state);
        if late {
            if self.runtime_async_observations_enabled() {
                self.observe_runtime_queued("late_model_usage_receipt", physical_attempt_id,
                    serde_json::json!({
                        "sampling_request_id": sampling_request_id,
                        "physical_attempt_id": physical_attempt_id,
                        "usage": usage.receipt,
                        "output_tokens": usage.output_tokens,
                    }));
            }
            tracing::info!(target: "codex_core::turn_timing",
                { event.name = "codex.late_model_usage_receipt", sampling_request_id, physical_attempt_id,
                  usage_json = %serde_json::to_string(&usage.receipt).unwrap_or_default() },
                "late physical model usage receipt");
        }
    }

    pub fn record_model_estimator_model(&self, sampling: &str, attempt: &str, model: &str) {
        let mut state = self.state();
        if let Some(request) = state.model_requests.iter_mut().find(|request| request.has_attempt(sampling, attempt)) {
            request.estimator_model = Some(model.to_owned());
        }
    }

    /// Called under the session accounting lock, with no await before commit.
    pub fn claim_current_model_usage(
        &self, usage: &TokenUsage, delivered: Option<&codex_api::ResponseAttemptIdentity>,
    ) -> bool {
        // Unidentified legacy usage must not claim another attempt's receipt or
        // be discarded because an unrelated request already used that identity.
        let Some(delivered) = delivered else { return true; };
        let identity = (
            delivered.sampling_request_id.clone(),
            delivered.physical_attempt_id.clone(),
        );
        self.model_usage_receipts.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .claim(identity, usage)
    }

    pub fn note_sampling_receipt_published(&self, receipt: &SamplingAttemptUsageReceipt) {
        let key = (receipt.sampling_request_id.clone(), receipt.physical_attempt_id.clone());
        let mut receipts = self.model_usage_receipts.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if receipts.unpublished.get(&key) == Some(&receipt.usage) {
            receipts.unpublished.remove(&key);
        }
    }

    /// Snapshotted after worker settlement. Never consume accounting claims
    /// or discard a receipt merely because a previous append was interrupted.
    pub fn unpublished_sampling_receipts(&self) -> Vec<SamplingAttemptUsageReceipt> {
        self.model_usage_receipts.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .unpublished.iter().map(|((request, attempt), usage)| SamplingAttemptUsageReceipt {
                sampling_request_id: request.clone(),
                physical_attempt_id: attempt.clone(),
                usage: usage.clone(),
            }).collect()
    }

    /// Caller holds the session accounting lock through the synchronous commit.
    /// Mark the latest dispatch independently of bounded diagnostic detail.
    pub fn claim_unsettled_model_usage(&self) -> Vec<(TokenUsage, bool)> {
        let state = self.state();
        let latest = state.latest_dispatched_usage_identity.as_ref();
        let pending = std::mem::take(&mut self.model_usage_receipts
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner).pending);
        pending.into_iter().map(|(identity, usage)| (usage, latest == Some(&identity))).collect()
    }

    pub fn prompt_token_calibration_with_estimator(
        &self, model: &str, usage: &TokenUsage, local: i64,
    ) -> Option<(u64, u64)> {
        let input = usage.known_input()?;
        let (completed, primary, single_attempt, estimator_matches, usage_matches) = {
            let state = self.state();
            let request = state.model_requests.last()?;
            (
                request.completed_ns.is_some(),
                request.attempt_kind == TurnTimingAttemptKind::Primary,
                request.physical_attempt_ids.len() == 1,
                request.estimator_model.as_deref() == Some(model),
                request
                    .token_usage
                    .as_ref()
                    .is_some_and(|usage| usage.input_tokens == input as u64),
            )
        };
        (completed && primary && single_attempt && estimator_matches && usage_matches
            && input > 0 && local > 0)
            .then_some((local as u64, input as u64))
    }

    pub fn mark_model_responses_accounted(&self, count: u64) {
        let mut state = self.state();
        state.accounted_model_responses = state.accounted_model_responses.saturating_add(count);
    }

    pub fn unaccounted_model_request_count(&self) -> u64 {
        let state = self.state();
        u64::from(state.counters.model_request_count)
            .saturating_sub(state.proven_unsent_model_requests)
            .saturating_sub(state.accounted_model_responses)
    }

    /// Preserve transport timing and retry identity. Only a non-send receipt
    /// from that physical attempt can remove its provider usage obligation.
    pub fn exclude_proven_unsent_model_usage(&self, identity: &codex_api::ResponseAttemptIdentity) {
        let mut state = self.state();
        let key = (identity.sampling_request_id.clone(), identity.physical_attempt_id.clone());
        let mut receipts = self.model_usage_receipts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.completed_snapshot.is_some() || receipts.seen.contains(&key)
            || receipts.unreported.contains(&key)
        {
            return;
        }
        if let Some(request) = state.model_requests.iter_mut().rev()
            .find(|request| request.has_attempt(&key.0, &key.1))
        {
            if !request.dispatched_attempt_ids.contains(&key.1)
                || request.unreported_details(&key.1).1
                || !request.proven_unsent_attempt_ids.insert(key.1.clone())
            {
                return;
            }
        } else if receipts.evicted_unreported.get(&key).is_some_and(|(_, created)| !created) {
            receipts.evicted_unreported.remove(&key);
        } else {
            return;
        }
        state.proven_unsent_model_requests = state.proven_unsent_model_requests.saturating_add(1);
        if state.latest_dispatched_usage_identity.as_ref() == Some(&key) {
            let prior = state.prior_dispatched_usage_identity.take();
            // A cancelled pump can settle after the next send enters. If both
            // were unsent, rewind past both regardless of receipt order.
            state.latest_dispatched_usage_identity = prior.or_else(|| {
                state.model_requests.iter().rev().find_map(|request| {
                    let attempt = request.physical_attempt_ids.iter().rev().find(|id| {
                        request.dispatched_attempt_ids.contains(*id)
                            && !request.proven_unsent_attempt_ids.contains(*id)
                    })?;
                    Some((request.sampling_request_id.clone()?, attempt.clone()))
                })
            });
        } else if state.prior_dispatched_usage_identity.as_ref() == Some(&key) {
            state.prior_dispatched_usage_identity = None;
        }
    }

    /// Whether the most recently dispatched physical attempt has reported usage.
    pub fn latest_dispatched_model_usage_observed(&self) -> bool {
        let state = self.state();
        let Some(identity) = state.latest_dispatched_usage_identity.as_ref() else {
            return false;
        };
        self.model_usage_receipts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .seen.contains(identity)
    }

    /// Dispatched attempts the provider never reported usage for, each with the
    /// local prompt estimate of the request it carried and whether the provider
    /// had acknowledged the response. Each is returned once.
    pub fn take_unreported_model_attempts(&self) -> Vec<(String, String, Option<u64>, bool)> {
        let state = self.state();
        let mut receipts = self.model_usage_receipts.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut rows = Vec::new();
        for ((sampling, attempt), (estimate, created)) in std::mem::take(&mut receipts.evicted_unreported) {
            if receipts.unreported.insert((sampling.clone(), attempt.clone())) {
                rows.push((sampling, attempt, estimate, created));
            }
        }
        for request in &state.model_requests {
            let Some(sampling) = request.sampling_request_id.as_ref() else { continue };
            for attempt in request.usage_attempt_ids() {
                let identity = (sampling.clone(), attempt.clone());
                if !receipts.seen.contains(&identity) && receipts.unreported.insert(identity) {
                    let (estimate, created) = request.unreported_details(attempt);
                    rows.push((sampling.clone(), attempt.clone(), estimate, created));
                }
            }
        }
        rows
    }
}
