//! Owns what this session's reliefs were expected to cost and what was billed.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::TokenUsage;

use crate::client::CACHE_COLD_AFTER_SECS;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::turn_timing::now_unix_timestamp_ms;

/// Recorded rewrites kept more than the fixed prefix cached only within about
/// this long of a request that had sent the whole history, and only half of
/// those did.
const UPLOAD_CREDIT_MS: i64 = 175 * 1_000;
const FULL_UPLOAD_MIN_TOKENS: i64 = 20_000;
/// Below this, a cut keeps too little to tell a credited prefix from the fixed one.
const LATE_CUT_MIN_SHARED_TOKENS: i64 = 50_000;
/// Growth over fewer requests is mostly noise.
const GROWTH_MIN_REQUESTS: i64 = 6;

#[derive(Clone, Debug, serde::Serialize)]
pub(super) struct ReliefPrediction {
    /// The retirement attempt, or none for a summary.
    pub(super) event_id: Option<String>,
    pub(super) relief: &'static str,
    pub(super) prompt_tokens: i64,
    pub(super) uncached_tokens: i64,
    /// Unchanged history before the cut, and the chance taken that it stays cached.
    pub(super) shared_tokens: i64,
    pub(super) prefix_credit: f64,
}

/// The reliefs of this process. A resumed session starts without measurements.
#[derive(Default)]
pub(crate) struct ReliefLedger(Mutex<Entries>);

#[derive(Default)]
struct Entries {
    awaiting_bill: Option<ReliefPrediction>,
    last_response_ms: Option<i64>,
    last_full_upload_ms: Option<i64>,
    late_cuts: u32,
    late_cuts_credited: u32,
    /// Input of the first and the latest request since the last relief, and
    /// how many requests lie between them.
    window: Option<(i64, i64, i64)>,
}

impl ReliefLedger {
    pub(in crate::session) fn of(sess: &Session) -> Arc<Self> {
        sess.services.session_extension_data.get_or_init(Self::default)
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A resumed thread carries the time of its last recorded activity.
    pub(in crate::session) fn resume(&self, history: &[RolloutItem]) {
        self.entries().last_response_ms = history.iter().rev().find_map(|item| match item {
            RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => Some(event.completed_at_ms),
            _ => None,
        });
    }

    /// Long idleness is the only accepted evidence. A restart alone is not:
    /// a recorded one was still 97 percent cached.
    pub(super) fn cache_expired(&self) -> bool {
        self.entries().last_response_ms.is_some_and(|last| {
            now_unix_timestamp_ms().saturating_sub(last) / 1_000 > CACHE_COLD_AFTER_SECS as i64
        })
    }

    pub(super) fn expect(&self, prediction: ReliefPrediction) {
        let mut entries = self.entries();
        entries.window = None;
        entries.awaiting_bill = Some(prediction);
    }

    /// A summary went in, automatic or requested.
    pub(crate) async fn expect_after_summary(sess: &Session, turn: &TurnContext, relief: &'static str, fixed_prefix_tokens: i64) {
        let prompt_tokens = sess.get_context_tokens_for_turn(turn).await;
        Self::of(sess).expect(ReliefPrediction {
            event_id: None,
            relief,
            prompt_tokens,
            uncached_tokens: prompt_tokens.saturating_sub(fixed_prefix_tokens).max(0),
            shared_tokens: 0,
            prefix_credit: 0.0,
        });
    }

    /// A rollback installs another prompt than the one that was measured or relieved.
    pub(in crate::session) fn history_replaced(&self) {
        let mut entries = self.entries();
        entries.window = None;
        entries.awaiting_bill = None;
    }

    pub(super) fn growth_per_request(&self) -> Option<i64> {
        let (first, last, requests) = self.entries().window?;
        (requests >= GROWTH_MIN_REQUESTS && last > first).then(|| (last - first) / requests)
    }

    /// Chance that unchanged history before a cut is still cached.
    pub(super) fn prefix_credit(&self) -> f64 {
        let entries = self.entries();
        let recent = entries.last_full_upload_ms
            .is_some_and(|sent| now_unix_timestamp_ms().saturating_sub(sent) <= UPLOAD_CREDIT_MS);
        if recent {
            f64::from(entries.late_cuts_credited + 1) / f64::from(entries.late_cuts + 2)
        } else {
            0.0
        }
    }

    /// Take in the bill of a completed request. The first one after a relief
    /// settles its prediction: the returned record holds both.
    fn settle(&self, usage: &TokenUsage) -> Option<serde_json::Value> {
        let input = usage.known_input()?;
        let cached = usage.known_cached_input()?;
        let uncached = input.saturating_sub(cached).max(0);
        let now = now_unix_timestamp_ms();
        let mut entries = self.entries();
        entries.last_response_ms = Some(now);
        entries.window = Some(match entries.window {
            Some((first, _, requests)) => (first, input, requests + 1),
            None => (input, input, 0),
        });
        let since_upload = entries.last_full_upload_ms.map(|sent| now.saturating_sub(sent));
        // The first request after a relief sends the whole history as well,
        // also when part of it was still cached.
        if entries.awaiting_bill.is_some()
            || (uncached >= FULL_UPLOAD_MIN_TOKENS && uncached.saturating_mul(2) >= input)
        {
            entries.last_full_upload_ms = Some(now);
        }
        let predicted = entries.awaiting_bill.take()?;
        if predicted.prefix_credit > 0.0 && predicted.shared_tokens >= LATE_CUT_MIN_SHARED_TOKENS {
            entries.late_cuts += 1;
            entries.late_cuts_credited += u32::from(cached.saturating_mul(2) >= predicted.shared_tokens);
        }
        Some(serde_json::json!({
            "predicted": predicted,
            "billed": {"input_tokens": input, "cached_tokens": cached, "uncached_tokens": uncached},
            "since_full_upload_ms": since_upload,
        }))
    }

    pub(in crate::session) async fn observe_response(sess: &Session, usage: Option<&TokenUsage>) {
        let Some(usage) = usage else { return };
        if let Some(outcome) = Self::of(sess).settle(usage) {
            sess.record_diagnostic("context_relief_outcome", outcome).await;
        }
    }
}
