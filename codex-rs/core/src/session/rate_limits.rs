//! Owns the account quota a session last observed.

use codex_protocol::error::UsageLimitReachedError;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::TokenCountEvent;

use crate::client_common::{QuotaContext, QuotaSource};
use crate::session::Session;
use crate::session::turn_context::TurnContext;

impl Session {
    pub(crate) async fn bind_rate_limit_account(
        &self,
        turn_context: &TurnContext,
        account: Option<crate::responses_retry::AccountChangeIdentity>,
    ) {
        let account_known = account.is_some();
        let mut state = self.state.lock().await;
        let account_changed = state.bind_rate_limit_account(account);
        turn_context.turn_timing_state.bind_credit_balance_scope(
            account_known,
            account_changed,
            state.active_rate_limit_credits(),
        );
    }

    /// A refused request can report the quota that refused it. Bind the account
    /// that sent it first: binding clears what was stored for another account.
    pub(crate) async fn record_refusal_quota(
        &self,
        turn_context: &TurnContext,
        refusal: &UsageLimitReachedError,
        context: &QuotaContext,
    ) {
        if let Some(rate_limits) = refusal.rate_limits.as_deref() {
            self.update_rate_limits(turn_context, rate_limits.clone(), QuotaSource::Refusal, context).await;
        }
    }

    pub(crate) async fn update_rate_limits(
        &self,
        turn_context: &TurnContext,
        new_rate_limits: RateLimitSnapshot,
        source: QuotaSource,
        context: &QuotaContext,
    ) {
        turn_context
            .turn_timing_state
            .observe_credits(new_rate_limits.credits.as_ref());
        turn_context
            .turn_timing_state
            .record_provider_quota_windows(&new_rate_limits, source, context);
        // Quota changes are not model usage receipts. In particular, quota at
        // the start of a request must not publish the previous request's usage.
        let rate_limits = {
            let mut state = self.state.lock().await;
            state.set_rate_limits(new_rate_limits);
            state.active_rate_limits().cloned()
        };
        self.send_token_count(turn_context, TokenCountEvent { usage_source: None, info: None, rate_limits, sampling_attempt: None }).await;
    }
}
