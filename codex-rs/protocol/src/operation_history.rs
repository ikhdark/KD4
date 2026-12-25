//! Owns the fixed texts of an operation history advisory. The journal writes
//! them; the display drops a first-attempt advisory that says only these.

pub const RETRY_POLICY: &str = "memory_is_not_authorization_or_a_permanent_retry_ban; unresolved_effects_require_owner_recovery_regardless_of_observed_state; settled_no_effects_transient_failures_allow_reconsideration";
pub const FAILURE_GROUPING: &str = "typed_failure_context_not_proven_shared_cause";
pub const STATE_COVERAGE: &str = "observed_revisions_only_external_changes_unknown";
