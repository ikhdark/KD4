//! Owns when one request may exceed the soft context limit.

use crate::session::turn_execution::SamplingRequestBaselines;

/// Recorded final-answer requests used at most ~1.5K output and reasoning tokens.
pub(super) const FINAL_ANSWER_TOKEN_RESERVE: i64 = 8_192;

/// The permission for one request of this turn to exceed the soft limit.
/// Prepared-prompt admission still checks the physical reserve of the exact prompt.
pub(in crate::session::turn) struct SoftLimitWaiver {
    /// The turn has used its one deferral. Revoking a waiver does not restore it.
    deferral_spent: bool,
    /// Granted while planning the turn, before a request existed to bind it to.
    planned: bool,
    /// Granted after sampling, for the next request with this user-intent epoch
    /// and relevant-state fingerprint. It holds until a request completes.
    bound: Option<(u64, String)>,
}

impl SoftLimitWaiver {
    pub(in crate::session::turn) fn new(planned: bool) -> Self {
        Self {
            deferral_spent: false,
            planned,
            bound: None,
        }
    }

    pub(super) fn deferral_spent(&self) -> bool {
        self.deferral_spent
    }

    pub(super) fn grant(&mut self, user_intent_epoch: u64, relevant_state_fingerprint: String) {
        self.deferral_spent = true;
        self.bound = Some((user_intent_epoch, relevant_state_fingerprint));
    }

    /// Whether the request about to be dispatched may exceed the soft limit.
    pub(in crate::session::turn) fn take_for_request(
        &mut self,
        user_intent_epoch: u64,
        request_baselines: &SamplingRequestBaselines,
    ) -> bool {
        let planned = std::mem::take(&mut self.planned);
        self.deferral_spent |= planned;
        planned || self.bound.as_ref().is_some_and(|(epoch, fingerprint)|
            *epoch == user_intent_epoch
                && *fingerprint == request_baselines.relevant_state_fingerprint())
    }

    pub(in crate::session::turn) fn request_completed(&mut self) {
        self.bound = None;
    }

    /// The context it was granted for is gone.
    pub(in crate::session::turn) fn revoke(&mut self) {
        self.planned = false;
        self.bound = None;
    }
}

/// Defer once for terminal synthesis or a qualified warm prefix while the
/// next request has physical headroom. Continued pressure compacts on the
/// next check, and a provider overflow still compacts and retries.
/// `active_context_tokens` is server usage plus the unsent tail, not the
/// local whole-prompt estimate.
pub(in crate::session::turn) fn can_defer_compaction_once(
    eligible: bool,
    active_context_tokens: i64,
    context_window: Option<i64>,
) -> bool {
    eligible
        && context_window.is_some_and(|window| {
            active_context_tokens.saturating_add(FINAL_ANSWER_TOKEN_RESERVE) <= window
        })
}
