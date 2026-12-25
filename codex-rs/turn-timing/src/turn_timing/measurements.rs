//! Bounded evidence attached to the existing terminal timing snapshot.
//! Facts are recorded at transport/result ownership boundaries. Semantic work
//! labels are explicit assertions, never inferred from a failed call or edit.
use super::*;
use super::labels::{AttemptRetention, RecoveryOutcome};
use codex_protocol::timing::ModelAttemptOutcome;
use serde_json::Value;

mod annotations;
mod budgets;
mod closures;
pub use budgets::BudgetDecision;
mod runtime;
mod snapshot;
mod structural;
mod final_candidate;
mod model_input;
mod physical_attempts;
mod provider_quota;
mod request_owner;
mod tool_results;
mod causal_links;
mod steering;
pub use structural::structural_observer_for_source;
pub use request_owner::ModelRequestOwnerGuard;
use annotations::REQUEST_ANNOTATION_FIELDS;
use model_input::LOGICAL_CONTEXT_BASIS;
use provider_quota::QuotaReading;

const LIMIT: usize = 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Capture {
    pub(super) app_server: super::app_server::Capture,
    pub(super) performance: super::performance::Capture,
    pub(super) operations: super::operations::Capture,
    enabled: bool,
    budgets: budgets::Inventory,
    structural: structural::Inventory,
    actual_quota_updates: u64,
    dropped_quota_transitions: u64,
    quota_updates: Vec<QuotaReading>,
    actual_attempts: u64,
    actual_logical_requests: u64,
    actual_outputs: u64,
    attempts: BTreeMap<String, Value>,
    outputs: BTreeMap<String, Value>,
    annotations: BTreeMap<String, Value>,
    next_annotation_ordering_gaps: u64,
    annotation_admission_conflicts: u64,
    dependency_annotations: BTreeMap<String, Value>,
    nested_dependencies: BTreeMap<String, Value>,
    nested_cell_parents: BTreeMap<String, ToolExecutionId>,
    nested_parent_joins: closures::Closures,
    steering_notices: BTreeMap<&'static str, u32>,
    /// Per advice kind: next tool continuations that did, and did not, change
    /// in the way the notice asked for.
    steering_outcomes: BTreeMap<&'static str, [u32; 2]>,
    tool_relay_deliveries: BTreeMap<String, u64>,
    tool_handler_lifecycle_omissions: BTreeMap<String, u32>,
    causal_agents: Vec<Value>,
    dropped_causal_records: u64,
    recovery_evidence: Option<Value>,
    dropped_attempts: u64,
    dropped_outputs: u64,
    actual_nested_results: u64,
    nested_results: BTreeMap<String, Value>,
    dropped_nested_results: u64,
    actual_artifact_recoveries: u64,
    artifact_recoveries: BTreeMap<(String, u64), Value>,
    dropped_artifact_recoveries: u64,
    actual_context_retirements: u64,
    // Frozen snapshots share immutable rows; terminal serialization still includes every fact.
    context_retirements: BTreeMap<String, Arc<Value>>,
    dropped_context_retirements: u64,
    actual_input_prefixes: u64,
    input_prefixes: BTreeMap<String, Value>,
    dropped_input_prefixes: u64,
    output_exposures: BTreeMap<String, Value>,
    output_exposure_edges: usize,
    dropped_output_exposures: u64,
    final_candidates: BTreeMap<String, Value>,
    request_owner_ends: closures::Closures,
    unbound_request_owners: u64,
    tool_owner_ends: closures::Closures,
}

fn text(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|value| !value.trim().is_empty() && value.len() <= 256)
}

impl Capture {
    pub(super) fn logical_request(&mut self) -> u64 {
        self.enabled = true;
        self.actual_logical_requests = self.actual_logical_requests.saturating_add(1);
        self.actual_logical_requests
    }

}
