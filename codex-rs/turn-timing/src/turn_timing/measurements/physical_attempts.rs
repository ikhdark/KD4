//! Owns the evidence row of one physical model attempt.

use codex_protocol::timing::ModelAttemptOutcome;
use serde_json::Value;
use serde_json::json;

use super::Capture;
use super::LIMIT;
use super::super::*;
use super::super::labels::AttemptRetention;
use super::super::labels::WorkKind;

impl Capture {
    /// Returns false when the canonical measurement inventory has no slot.
    pub(in crate::turn_timing) fn dispatch(
        &mut self,
        request: &str,
        attempt: &str,
        elapsed_ns: u128,
        retry: bool,
    ) -> bool {
        let at_ms = u128_to_u64_ms(elapsed_ns);
        self.enabled = true;
        self.actual_attempts = self.actual_attempts.saturating_add(1);
        if self.annotations.get("next").is_some_and(|row| row["afterRequestId"].as_str() != Some(request))
            && let Some(mut annotation) = self.annotations.remove("next") {
            if annotation["workKind"] != WorkKind::Rework.as_str()
                || annotation["revision"]["implementedAtMs"].as_u64().is_some_and(|milestone| milestone <= at_ms)
            {
                annotation["samplingRequestId"] = json!(request);
                if let Some(fields) = annotation.as_object_mut() { fields.remove("afterRequestId"); }
                // Removing the pending storage key frees the slot before transfer.
                self.annotations.insert(request.to_owned(), annotation);
            } else {
                // This is the actual target, not a later retry or request.
                self.next_annotation_ordering_gaps = self.next_annotation_ordering_gaps.saturating_add(1);
            }
        }
        if self.attempts.len() >= LIMIT {
            self.dropped_attempts = self.dropped_attempts.saturating_add(1);
            return false;
        }
        self.attempts.insert(attempt.to_owned(), json!({
            "request_id":request, "attempt_id":attempt, "parent_request_id":null,
            "start_time":elapsed_ns as f64 / 1e9, "first_token_time":null,
            "end_time":null, "outcome":null, "retention_status":AttemptRetention::Incomplete.as_str(),
            "recovery_reason":if retry { Some("native_model_retry") } else { None },
            "recovery_induced":retry,
            "recovery_event_id":if retry { Some(format!("retry:{attempt}")) } else { None },
            "recovery_evidence_ref":if retry { Some(format!("native:dispatch:{attempt}")) } else { None }
        }));
        true
    }

    pub(in crate::turn_timing) fn attempt_may_have_spilled(&self, attempt: &str) -> bool {
        self.dropped_attempts != 0 && !self.attempts.contains_key(attempt)
    }

    pub(in crate::turn_timing) fn finish(&mut self, attempt: &str, elapsed_ns: u128, outcome: ModelAttemptOutcome, progress: bool, usage: Option<&TokenUsage>) {
        // A request owner can outlive the physical attempt, for example during
        // retry backoff. Its later drop cannot revise an observed terminal row.
        if let Some(row) = self.attempts.get_mut(attempt)
            && row["outcome"].is_null()
        {
            row["end_time"] = json!(elapsed_ns as f64 / 1e9);
            row["outcome"] = json!(outcome.as_str());
            row["native_actionable_output_observed"] = json!(progress);
            row["retention_status"] = json!(AttemptRetention::Complete.as_str());
            if let Some(usage) = usage {
                Self::fill_attempt_usage(row, usage);
            }
        }
    }

    pub(in crate::turn_timing) fn record_attempt_usage(
        &mut self, request: &str, attempt: &str, usage: &TokenUsage,
    ) {
        let Some(row) = self.attempts.get_mut(attempt) else { return; };
        if row["request_id"].as_str() == Some(request) {
            Self::fill_attempt_usage(row, usage);
        }
    }

    fn fill_attempt_usage(row: &mut Value, usage: &TokenUsage) {
        for (field, observed) in [
            ("input_tokens", usage.known_input()),
            ("cached_tokens", usage.known_cached_input()),
            ("output_tokens", usage.known_output()),
            ("reasoning_tokens", usage.known_reasoning_output()),
        ] {
            if row[field].is_null() {
                row[field] = json!(observed);
            }
        }
        if row["output_tokens"].as_u64() == Some(0) {
            row["no_output"] = json!(true);
        }
    }

    pub(in crate::turn_timing) fn first_token(&mut self, request: &str, attempt: &str, elapsed_ns: u128) {
        if let Some(row) = self.attempts.get_mut(attempt)
            && row["request_id"].as_str() == Some(request)
        {
            let seconds = elapsed_ns as f64 / 1e9;
            if row["no_output"] != true
                && row["start_time"].as_f64().is_some_and(|start| start <= seconds)
                && row["first_token_time"].as_f64().is_none_or(|first| seconds < first)
            {
                row["first_token_time"] = json!(seconds);
            }
        }
    }
}

impl TurnTimingState {
    pub fn record_model_attempt_outcome(&self, attempt: &str, outcome: &str, progress: bool, usage: Option<&TokenUsage>) {
        let Some(outcome) = ModelAttemptOutcome::from_wire(outcome) else { return; };
        let observed = self.clock.sample().time.monotonic_ns;
        let mut archive = ArchiveProducer::default();
        let mut state = self.state();
        let Some(elapsed_ns) = state.event_offset_ns(observed) else { return; };
        // The transport can finish (including failure or cancellation) before
        // core drains the response queue. Stop model activity at this physical
        // attempt's endpoint, not on a later consumer poll or next dispatch.
        if state.active_provider_attempt.as_ref().is_some_and(|(_, id)| id == attempt) {
            state.end_provider_activity(observed);
        }
        let at_ms = u128_to_u64_ms(elapsed_ns);
        let may_have_spilled = state.measurements.attempt_may_have_spilled(attempt);
        let late = if state.completed_snapshot.is_some() {
            let row = state.measurements.attempts.get(attempt);
            (may_have_spilled || row.is_some_and(|row| row["outcome"].is_null())).then(|| {
                row.and_then(|row| row["request_id"].as_str()).map(str::to_owned)
            })
        } else { None };
        state.measurements.finish(attempt, elapsed_ns, outcome, progress, usage);
        if let Some(snapshot) = state.completed_snapshot.as_mut()
            && elapsed_ns <= snapshot.profile.inclusive_duration_ns
        {
            snapshot.profile.measurements.finish(attempt, elapsed_ns, outcome, progress, usage);
        }
        if may_have_spilled && state.completed_snapshot.is_none() {
            state.archive_model_record(&mut archive, || ArchiveEvent::ModelAttemptOutcome {
                physical_attempt_id: attempt.to_owned(), at_ms, outcome: outcome.as_str(),
                native_actionable_output_observed: progress, usage: usage.cloned(),
            });
        }
        drop(state);
        // A completed snapshot may already be serialized and its spill lane
        // sealed. Keep the first missing outcome in the linked process journal,
        // without reopening the turn or attributing it to the current request.
        if let Some(sampling_request_id) = late
            && self.runtime_async_observations_enabled()
        {
            self.observe_runtime_queued("late_model_attempt_outcome", attempt, json!({
                "sampling_request_id": sampling_request_id,
                "physical_attempt_id": attempt,
                "observed_offset_ns": u64::try_from(elapsed_ns).ok(),
                "outcome": outcome.as_str(),
                "native_actionable_output_observed": progress,
                "usage": usage.map(TurnTimingProviderTokenUsage::from),
            }));
        }
    }
}
