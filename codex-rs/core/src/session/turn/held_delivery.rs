//! Owns a tool-owned final result held back until its plan is reconciled.

use crate::session::turn_execution::AuthoritativeWaitOwnerResult;
use crate::session::turn_execution::SamplingRequestBaselines;

/// Tool-owned final text held for one ordinary plan-only reconciliation.
pub(super) struct BlockedNativeDelivery {
    pub(super) result: AuthoritativeWaitOwnerResult,
    pub(super) review: super::super::candidate_review::DeliveryScope,
    pub(super) user_intent_epoch: u64,
    pub(super) scope: SamplingRequestBaselines,
    pub(super) plan_revision: String,
    pub(super) superseded: usize,
}
