//! Owns whether managed requirements admit remote control for the current identity.

use codex_login::AuthManager;
use codex_login::auth::PolicyIdentity;
use tokio::sync::watch;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RemoteControlPolicy {
    #[default]
    Allowed,
    Unresolved,
    DisabledByRequirements,
}

/// Managed-requirements decision for remote control and the policy epoch it was made for.
pub(in crate::transport) type RemoteControlPolicyDecision = (RemoteControlPolicy, Option<u64>);

/// Whether `decision` admits remote control at the current policy epoch. Managed requirements
/// are fetched per account, so a decision made before the current identity completed a missing
/// account id needs a re-check first.
pub(super) fn policy_admits(decision: RemoteControlPolicyDecision, identity: PolicyIdentity) -> bool {
    decision == (RemoteControlPolicy::Allowed, Some(identity.current_epoch))
}

/// Whether `decision` was made for the current authenticated identity, possibly before that
/// identity completed a missing account id within its login lifecycle.
pub(super) fn policy_decided_for_identity(
    decision: RemoteControlPolicyDecision,
    identity: PolicyIdentity,
) -> bool {
    decision.1.is_some_and(|epoch| identity.includes(epoch))
}

/// Whether the decision published on `policy` admits remote control for the current identity.
pub(super) fn policy_admits_current_identity(
    policy: &watch::Receiver<RemoteControlPolicyDecision>,
    auth_manager: &AuthManager,
) -> bool {
    auth_manager
        .with_policy_identity(|identity| policy_admits(*policy.borrow(), identity))
        .unwrap_or(false)
}
