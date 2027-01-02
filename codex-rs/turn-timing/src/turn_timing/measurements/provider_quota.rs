//! Decides which provider quota readings stay in the bounded inventory.

use serde_json::Value;
use serde_json::json;

use super::Capture;
use super::super::*;
use crate::turn_timing::NANOS_PER_MILLISECOND;
use crate::turn_timing::TurnTimingState;

const QUOTA_LIMIT: usize = 128;

// Context changes (including a first sighting or rollover) are useful, but
// aren't comparable percentage transitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum QuotaReadingPriority {
    Repeat,
    Context,
    PercentageTransition,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct QuotaReading {
    pub(super) value: Arc<Value>,
    priority: QuotaReadingPriority,
    // Only the latest observation of a named bucket is a valid baseline. If
    // it's evicted, don't substitute an older retained row across the gap.
    bucket_tail: bool,
}

impl QuotaReadingPriority {
    fn compare(previous: &Value, current: &Value) -> Self {
        if previous["planType"] != current["planType"] || previous["accountScope"] != current["accountScope"] {
            return Self::Context;
        }
        let mut priority = Self::Repeat;
        for name in ["primary", "secondary"] {
            let (before, after) = (&previous[name], &current[name]);
            if before == after {
                continue;
            }
            if before["window_minutes"].as_i64().is_some()
                && before["window_minutes"] == after["window_minutes"]
                && before["resets_at"].as_i64().is_some()
                && before["resets_at"] == after["resets_at"]
                && let (Some(before), Some(after)) = (
                    before["used_percent"].as_f64(),
                    after["used_percent"].as_f64(),
                )
                && before != after
            {
                return Self::PercentageTransition;
            }
            priority = Self::Context;
        }
        priority
    }
}

impl Capture {
    pub(in crate::turn_timing) fn provider_quota_windows(
        &mut self,
        elapsed_ms: u64,
        snapshot: &codex_protocol::protocol::RateLimitSnapshot,
        source: codex_api::QuotaSource,
        context: &codex_api::QuotaContext,
    ) {
        if snapshot.primary.is_none() && snapshot.secondary.is_none() {
            return;
        }
        self.enabled = true;
        self.actual_quota_updates = self.actual_quota_updates.saturating_add(1);
        let limit_id = snapshot.limit_id.as_deref().filter(|id| !id.is_empty() && id.len() <= 128);
        let attempt = context.attempt.as_ref();
        let value = Arc::new(json!({
            "source": source,
            "samplingRequestId": attempt.map(|id| &id.sampling_request_id),
            "physicalAttemptId": attempt.map(|id| &id.physical_attempt_id),
            "accountScope": context.account_scope,
            "credits": snapshot.credits.as_ref().map(|credits| json!({
                "hasCredits": credits.has_credits,
                "unlimited": credits.unlimited,
                "balance": credits.balance.as_deref().filter(|s| s.len() <= 64)
                    .and_then(|s| s.parse::<f64>().ok()).filter(|n| n.is_finite() && *n >= 0.0),
            })),
            "limitReachedType": snapshot.rate_limit_reached_type,
            "atMs": elapsed_ms,
            "limitId": limit_id,
            "primary": snapshot.primary,
            "secondary": snapshot.secondary,
            "planType": snapshot.plan_type,
        }));
        let priority = if let Some(id) = limit_id
            && let Some(previous) = self
                .quota_updates
                .iter_mut()
                .rev()
                .find(|row| row.bucket_tail && row.value["limitId"].as_str() == Some(id))
        {
            previous.bucket_tail = false;
            QuotaReadingPriority::compare(&previous.value, &value)
        } else {
            QuotaReadingPriority::Context
        };

        if self.quota_updates.len() == QUOTA_LIMIT {
            // Keep the first and newest observations. Evict repeats before
            // context or percentage changes, preserving bucket baselines and
            // earlier rows when priorities tie.
            let (index, row) = self.quota_updates
                .iter()
                .enumerate()
                .skip(1)
                .rev()
                .min_by_key(|(_, row)| (row.priority, row.bucket_tail))
                .unwrap_or_else(|| unreachable!("a full quota inventory has an interior row"));
            if row.priority == QuotaReadingPriority::PercentageTransition {
                self.dropped_quota_transitions = self.dropped_quota_transitions.saturating_add(1);
            }
            self.quota_updates.remove(index);
        }
        self.quota_updates.push(QuotaReading {
            value,
            priority,
            bucket_tail: limit_id.is_some(),
        });
    }
}

impl TurnTimingState {
    pub fn record_provider_quota_windows(
        &self,
        snapshot: &codex_protocol::protocol::RateLimitSnapshot,
        source: codex_api::QuotaSource,
        context: &codex_api::QuotaContext,
    ) {
        let sample = self.clock.sample();
        let mut state = self.state();
        if state.completed_snapshot.is_none()
            && let Some(elapsed_ns) = state.elapsed_since_start(sample.time.monotonic_ns)
            && let Ok(elapsed_ms) = u64::try_from(elapsed_ns / NANOS_PER_MILLISECOND)
        {
            state.measurements.provider_quota_windows(elapsed_ms, snapshot, source, context);
        }
    }
}
