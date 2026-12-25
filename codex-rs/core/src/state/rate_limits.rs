//! Owns the rate limits known for the session's current account.

use codex_protocol::protocol::RateLimitSnapshot;

use crate::state::session::SessionState;

impl SessionState {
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
