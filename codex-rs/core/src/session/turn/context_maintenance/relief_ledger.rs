//! Owns what this session's reliefs were expected to cost, and what was billed and returned.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::TokenUsage;

use crate::client::CACHE_COLD_AFTER_SECS;
use crate::context_manager::ContextManager;
use crate::session::session::Session;
use crate::tool_history::ReturnedOutput;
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

/// Cache assumptions at publication. Only admission knows the whole next prompt.
#[derive(Clone, Debug)]
pub(in crate::session::turn) struct ReliefPrediction {
    /// The retirement attempt, or none for a summary.
    pub(super) event_id: Option<String>,
    pub(super) relief: &'static str,
    /// Unchanged history before the cut, and the chance taken that it stays cached.
    pub(super) shared_tokens: i64,
    /// Shared history excludes the estimated reusable prefix.
    pub(super) fixed_prefix_tokens: i64,
    pub(super) prefix_credit: f64,
}

/// The reliefs of this process. A resumed session starts without bills. What its trims
/// saw return is measured from its history.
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
    /// The trims of this thread, oldest first.
    trims: Vec<Trim>,
    /// The turn that looked up the trims of other threads, and their mean share.
    returned_to_others: Option<(String, f64)>,
}

struct Trim {
    event_id: String,
    /// Otherwise an earlier process or the parent of a fork published it, and
    /// that one stores what it saw.
    published_here: bool,
    /// Share of the retired text that was shown again, as last measured and stored.
    returned: Option<f64>,
    stored: Option<f64>,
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
        if let Some(event_id) = &prediction.event_id {
            entries.trims.push(Trim {
                event_id: event_id.clone(), published_here: true, returned: None, stored: None,
            });
        }
        entries.awaiting_bill = Some(prediction);
    }

    /// Measure the trims whose checkpoints are in this history. The others keep what
    /// they saw before a summary or rollback.
    pub(super) fn measure_returned(&self, history: &ContextManager) {
        let measured = history.returned_outputs();
        let trims = &mut self.entries().trims;
        for ReturnedOutput { event_id, share } in measured {
            match trims.iter_mut().find(|trim| trim.event_id == event_id) {
                Some(trim) => trim.returned = Some(share),
                None => trims.push(Trim {
                    event_id, published_here: false, returned: Some(share), stored: None,
                }),
            }
        }
    }

    pub(super) fn has_trimmed(&self) -> bool {
        self.entries().trims.iter().any(|trim| trim.published_here)
    }

    /// What this session's trims saw return and the store does not say yet.
    pub(super) fn unstored_shares(&self) -> Vec<(String, f64)> {
        self.entries().trims.iter()
            .filter(|trim| trim.published_here && trim.returned != trim.stored)
            .filter_map(|trim| Some((trim.event_id.clone(), trim.returned?)))
            .collect()
    }

    pub(super) fn note_stored(&self, event_id: &str, share: f64) {
        if let Some(trim) = self.entries().trims.iter_mut().find(|trim| trim.event_id == event_id) {
            trim.stored = Some(share);
        }
    }

    /// What each measured trim of this thread saw return.
    pub(super) fn returned_here(&self) -> Vec<f64> {
        self.entries().trims.iter().filter_map(|trim| trim.returned).collect()
    }

    pub(super) fn returned_to_others(&self, turn_id: &str) -> Option<f64> {
        self.entries().returned_to_others.as_ref()
            .filter(|(turn, _)| turn == turn_id)
            .map(|(_, share)| *share)
    }

    pub(super) fn note_returned_to_others(&self, turn_id: &str, share: f64) {
        self.entries().returned_to_others = Some((turn_id.to_owned(), share));
    }

    /// A summary went in, automatic or requested.
    pub(crate) fn expect_after_summary(sess: &Session, relief: &'static str, fixed_prefix_tokens: i64) {
        Self::of(sess).expect(ReliefPrediction {
            event_id: None,
            relief,
            shared_tokens: 0,
            fixed_prefix_tokens,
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

    /// Transfer the prediction to the first accepted stream. If it is dropped
    /// or never reports usage, a later continuation cannot settle its bill.
    pub(in crate::session::turn) fn claim_prediction(&self) -> Option<ReliefPrediction> {
        self.entries().awaiting_bill.take()
    }

    fn settle(
        &self,
        prediction: Option<ReliefPrediction>,
        prompt_tokens: i64,
        usage: Option<&TokenUsage>,
    ) -> Option<serde_json::Value> {
        let now = now_unix_timestamp_ms();
        let mut entries = self.entries();
        entries.last_response_ms = Some(now);
        let usage = usage?;
        let input = usage.known_input()?;
        let cached = usage.known_cached_input()?;
        let uncached = input.saturating_sub(cached).max(0);
        entries.window = Some(match entries.window {
            Some((first, _, requests)) => (first, input, requests + 1),
            None => (input, input, 0),
        });
        let since_upload = entries.last_full_upload_ms.map(|sent| now.saturating_sub(sent));
        // The first request after a relief sends the whole history as well,
        // also when part of it was still cached.
        if prediction.is_some()
            || (uncached >= FULL_UPLOAD_MIN_TOKENS && uncached.saturating_mul(2) >= input)
        {
            entries.last_full_upload_ms = Some(now);
        }
        let predicted = prediction?;
        let body = prompt_tokens.saturating_sub(predicted.fixed_prefix_tokens).max(0);
        let shared = predicted.shared_tokens.min(body);
        if predicted.prefix_credit > 0.0 && shared >= LATE_CUT_MIN_SHARED_TOKENS {
            entries.late_cuts += 1;
            let cached_history = cached.saturating_sub(predicted.fixed_prefix_tokens).max(0);
            entries.late_cuts_credited += u32::from(cached_history.saturating_mul(2) >= shared);
        }
        let forecast = super::relief_economics::expected_miss(body as f64, shared as f64, predicted.prefix_credit);
        Some(serde_json::json!({
            "predicted": {
                "event_id": predicted.event_id, "relief": predicted.relief,
                "prompt_tokens": prompt_tokens, "uncached_tokens": forecast,
                "shared_tokens": shared, "prefix_credit": predicted.prefix_credit,
            },
            "billed": {"input_tokens": input, "cached_tokens": cached, "uncached_tokens": uncached},
            "since_full_upload_ms": since_upload,
        }))
    }

    pub(in crate::session::turn) async fn observe_response(
        sess: &Session,
        prediction: Option<ReliefPrediction>,
        prompt_tokens: i64,
        usage: Option<&TokenUsage>,
    ) {
        if let Some(outcome) = Self::of(sess).settle(prediction, prompt_tokens, usage) {
            sess.record_diagnostic("context_relief_outcome", outcome).await;
        }
    }
}
