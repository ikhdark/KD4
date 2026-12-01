//! Persisted operation-attempt records and pure retry advice; capture remains in core.
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::OnceLock;

use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct OperationAttempt {
    pub thread_id: String,
    pub turn_id: String,
    pub call_id: String,
    source: Value,
    strategy: codex_tools::ToolName,
    pub operation: String,
    input_revision: Option<String>,
    #[serde(default)]
    effective_input_known: bool,
    parameters: Option<Value>,
    backend: Value,
    configuration_revision: String,
    observed_state_revision: String,
    outcome: String,
    failure_code: Option<ToolFailureCode>,
    fingerprint: Option<String>,
    original_failure: Option<ToolFailure>,
    #[serde(skip)]
    pub recovery_deferred: bool,
}

/// Share untouched operations across copy-on-write tool-history snapshots.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct OperationAttempts(Arc<AttemptArchive>);

/// The checkpoint still stores the ordered owner records as an array. The live
/// summaries hold positions into that array, never copies of owner diagnostics.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
struct AttemptArchive {
    attempts: Vec<Arc<OperationAttempt>>,
    #[serde(skip)]
    index: OnceLock<AttemptIndex>,
}

impl AttemptArchive {
    fn index(&self, operation: &str) -> &AttemptIndex {
        self.index.get_or_init(|| {
            let mut index = AttemptIndex::default();
            for (position, attempt) in self.attempts.iter().enumerate() {
                index.insert_identity(attempt);
                // Legacy advisory lookup checked both the bucket and record.
                if attempt.operation == operation {
                    index.record_input(attempt, position);
                }
            }
            index
        })
    }
}

impl OperationAttempts {
    pub(crate) fn record(&mut self, attempt: &OperationAttempt) -> bool {
        if self.0.index(&attempt.operation).contains_identity(attempt) {
            return false;
        }
        let archive = Arc::make_mut(&mut self.0);
        let index = archive.index.get_mut().expect("operation index was initialized");
        index.insert_identity(attempt);
        index.record_input(attempt, archive.attempts.len());
        archive.attempts.push(Arc::new(attempt.clone()));
        true
    }

    pub(crate) fn advisory_for(previous: Option<&Self>, attempt: &OperationAttempt) -> Value {
        let (Some(previous), Some(revision)) = (previous, attempt.input_revision.as_deref()) else {
            return attempt.advisory(&[], None);
        };
        attempt.advisory(
            &previous.0.attempts,
            previous.0.index(&attempt.operation).by_input.get(revision),
        )
    }
}

#[derive(Clone, Debug, Default)]
struct AttemptIndex {
    calls_by_thread: BTreeMap<String, BTreeSet<String>>,
    by_input: BTreeMap<String, AttemptInputHistory>,
}

impl AttemptIndex {
    fn contains_identity(&self, attempt: &OperationAttempt) -> bool {
        self.calls_by_thread
            .get(&attempt.thread_id)
            .is_some_and(|calls| calls.contains(&attempt.call_id))
    }

    fn insert_identity(&mut self, attempt: &OperationAttempt) {
        self.calls_by_thread
            .entry(attempt.thread_id.clone())
            .or_default()
            .insert(attempt.call_id.clone());
    }

    fn record_input(&mut self, attempt: &OperationAttempt, position: usize) {
        let Some(revision) = &attempt.input_revision else {
            return;
        };
        let by_input = self.by_input.entry(revision.clone()).or_default();
        by_input.attempts += 1;
        let unsuccessful = attempt.unsuccessful();
        if unsuccessful {
            by_input.unsuccessful += 1;
            by_input.latest_unsuccessful = Some(position);
        }
        if attempt.effective_input_known {
            let state = by_input
                .by_configuration
                .entry(attempt.configuration_revision.clone())
                .or_default()
                .entry(attempt.observed_state_revision.clone())
                .or_default();
            state.latest = position;
            if unsuccessful {
                state.unsuccessful += 1;
                state.latest_unsuccessful = Some(position);
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
struct AttemptInputHistory {
    attempts: usize,
    unsuccessful: usize,
    latest_unsuccessful: Option<usize>,
    by_configuration: BTreeMap<String, BTreeMap<String, AttemptStateHistory>>,
}

impl AttemptInputHistory {
    fn matching_state(&self, attempt: &OperationAttempt) -> Option<&AttemptStateHistory> {
        if !attempt.effective_input_known {
            return None;
        }
        self.by_configuration
            .get(&attempt.configuration_revision)?
            .get(&attempt.observed_state_revision)
    }
}

#[derive(Clone, Debug, Default)]
struct AttemptStateHistory {
    latest: usize,
    unsuccessful: usize,
    latest_unsuccessful: Option<usize>,
}

pub struct OperationAttemptInput {
    pub thread_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub source: Value,
    pub strategy: codex_tools::ToolName,
    pub operation: String,
    pub input_revision: Option<String>,
    pub effective_input_known: bool,
    pub parameters: Option<Value>,
    pub backend: Value,
    pub configuration_revision: String,
    pub observed_state_revision: String,
}

pub fn digest(value: Value) -> String {
    crate::tool_history::sha256(
        codex_config::schema::canonicalize(&value)
            .to_string()
            .as_bytes(),
    )
}

impl OperationAttempt {
    pub fn new(input: OperationAttemptInput) -> Self {
        Self {
            thread_id: input.thread_id, turn_id: input.turn_id, call_id: input.call_id,
            source: input.source, strategy: input.strategy, operation: input.operation,
            input_revision: input.input_revision, effective_input_known: input.effective_input_known,
            parameters: input.parameters, backend: input.backend,
            configuration_revision: input.configuration_revision, observed_state_revision: input.observed_state_revision,
            outcome: "unknown".into(), failure_code: None, fingerprint: None,
            original_failure: None, recovery_deferred: false,
        }
    }

    pub fn settle_outcome(&mut self, outcome: codex_tools::ToolOutputOutcome, failure: Option<ToolFailure>) {
        self.outcome = match outcome {
            codex_tools::ToolOutputOutcome::Success => "success",
            codex_tools::ToolOutputOutcome::Failure => "failure",
            codex_tools::ToolOutputOutcome::TimedOut => "timed_out",
            codex_tools::ToolOutputOutcome::Skipped => "skipped",
            codex_tools::ToolOutputOutcome::Yielded => "yielded",
        }.into();
        if let Some(failure) = failure { self.record_failure(failure); }
    }
    fn unsuccessful(&self) -> bool {
        matches!(self.outcome.as_str(), "failure" | "timed_out")
    }

    pub fn mark_requested_input(&mut self) {
        self.effective_input_known = false;
    }

    fn record_failure(&mut self, failure: ToolFailure) {
        self.failure_code = Some(failure.code);
        // These coarse/legacy categories do not establish a cause. Keep
        // each instance distinct rather than hashing its diagnostic prose.
        if self.effective_input_known
            && self.input_revision.is_some()
            && !matches!(
                failure.code,
                ToolFailureCode::Failed | ToolFailureCode::UncertainEffects
            )
        {
            self.fingerprint = Some(digest(serde_json::json!({
                "version": 1, "operation": self.operation, "input": self.input_revision,
                "configuration": self.configuration_revision,
                "observed_state": self.observed_state_revision, "code": failure.code,
                "fields": failure.field_errors,
            })));
        }
        self.original_failure = Some(failure);
    }

    fn advisory(&self, attempts: &[Arc<Self>], input: Option<&AttemptInputHistory>) -> Value {
        let state = input.and_then(|input| input.matching_state(self));
        // A later success supersedes uncertainty for this exact observed state.
        // Unknown effective input cannot establish an unchanged retry.
        let recovery_required = state
            .map(|state| &attempts[state.latest])
            .filter(|attempt| attempt.unsuccessful())
            .and_then(|attempt| attempt.original_failure.as_ref())
            .is_some_and(|failure| {
                let admission_refused = self.strategy.namespace.as_deref() == Some("agents")
                    && self.strategy.name == "spawn_agent"
                    && failure.dispatch_state
                    == Some(codex_protocol::tool_failure::ToolDispatchState::NotAdmitted)
                    && failure.execution_state == codex_protocol::tool_failure::ToolExecutionState::Completed
                    && failure.code == ToolFailureCode::Failed
                    && failure.live_operations.is_empty();
                // Fresh admission does not duplicate a refused dispatch. This
                // is not a no-effects claim or permission to skip current gates.
                !admission_refused && (failure.effects == codex_protocol::tool_failure::ToolEffectsState::Unknown
                || failure.execution_state == codex_protocol::tool_failure::ToolExecutionState::Unknown
                || !failure.live_operations.is_empty())
            });
        // All these records have the same exact strategy and parameters. Surface
        // its latest relevant failure and occurrence count, not an ever-growing
        // transcript. Every original instance remains in the history journal.
        let same_state_failure = state.and_then(|state| state.latest_unsuccessful);
        let last_failure = same_state_failure
            .or_else(|| input.and_then(|input| input.latest_unsuccessful))
            .map(|position| &attempts[position]);
        serde_json::json!({
            "version": 1, "instance": {
                "thread_id": self.thread_id, "turn_id": self.turn_id, "call_id": self.call_id,
                "source": self.source, "strategy": self.strategy, "operation": self.operation,
                "input_revision": self.input_revision, "backend": self.backend,
                "effective_input_known": self.effective_input_known,
                "configuration_revision": self.configuration_revision,
                "observed_state_revision": self.observed_state_revision,
                "outcome": self.outcome, "failure_code": self.failure_code,
                "fingerprint": self.fingerprint,
            },
            "grouping": "typed_failure_context_not_proven_shared_cause",
            "state_coverage": "observed_revisions_only_external_changes_unknown",
            "parameters_and_original_result": {"thread_id": self.thread_id,
                "turn_id": self.turn_id, "call_id": self.call_id},
            "previous_attempt_count": input.map_or(0, |input| input.attempts),
            "previous_unsuccessful_attempt_count": input.map_or(0, |input| input.unsuccessful),
            "unchanged_unsuccessful_attempt_count": state.map_or(0, |state| state.unsuccessful),
            "recovery_required": recovery_required,
            "last_unsuccessful_attempt": last_failure.map(|attempt| serde_json::json!({
                "thread_id": attempt.thread_id, "turn_id": attempt.turn_id,
                "call_id": attempt.call_id, "source": attempt.source,
                "strategy": attempt.strategy, "parameters_revision": attempt.input_revision,
                "outcome": attempt.outcome, "failure_code": attempt.failure_code,
                "fingerprint": attempt.fingerprint,
                "owner_failure": attempt.original_failure,
                "same_observed_state": same_state_failure.is_some(),
            })),
            "retry_policy": "memory_is_not_authorization_or_a_permanent_retry_ban; unchanged_uncertain_attempts_require_owner_recovery_first; changed_state_or_settled_no_effects_transient_failures_allow_reconsideration",
        })
    }

    /// Reuse the original owner's recovery, not a generic retry prohibition.
    /// Transient, settled no-effects failures remain eligible for retry.
    pub fn recovery_preflight(&mut self, advisory: &Value) -> Option<ToolFailure> {
        if advisory["recovery_required"] != true {
            return None;
        }
        let previous = &advisory["last_unsuccessful_attempt"];
        let owner: ToolFailure = serde_json::from_value(previous["owner_failure"].clone()).ok()?;
        // Repeating an owner-issued continuation is recovery, not a replacement
        // launch. Compare the verified handle's arguments, not diagnostic text.
        if owner.live_operations.iter().any(|handle| {
            self.strategy.to_string() == handle.tool
                && self.parameters.as_ref().is_some_and(|parameters| {
                    parameters["kind"] == "function" && parameters["arguments"] == handle.arguments
                })
        }) {
            return None;
        }
        let mut failure = ToolFailure::no_effects(ToolFailureCode::UncertainEffects,
            "Unchanged retry was not started: recover the previous invocation's uncertain effects or live operation first.");
        failure.safe_next_actions = owner.safe_next_actions;
        failure.live_operations = owner.live_operations;
        failure.details = Some(serde_json::json!({
            "retry_path_preflight": true,
            "prior_effects": owner.effects,
            "operation_history": retry_advice_for_delivery(advisory),
        }));
        self.recovery_deferred = true;
        Some(failure)
    }
}
/// Bound the historical diagnostic only at delivery. Preflight and repeat
/// detection still use the exact owner record, including continuation arguments.
pub fn retry_advice_for_delivery(advisory: &Value) -> Cow<'_, Value> {
    const MAX_OWNER_FAILURE_BYTES: usize = 2048;

    struct Remaining(usize);
    impl std::io::Write for Remaining {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| {
                std::io::Error::other("retry diagnostic exceeds delivery budget")
            })?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let Some((fields, previous, owner)) = (|| {
        let fields = advisory.as_object()?;
        let previous = fields.get("last_unsuccessful_attempt")?.as_object()?;
        let owner = previous.get("owner_failure")?.as_object()?;
        Some((fields, previous, owner))
    })() else {
        return Cow::Borrowed(advisory);
    };
    if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), owner).is_ok() {
        return Cow::Borrowed(advisory);
    }

    let message = owner.get("message").and_then(Value::as_str).unwrap_or_default();
    // Even if every byte needs JSON escaping, this prefix fits the envelope.
    let end = message.floor_char_boundary(message.len().min(192));
    let mut summary = serde_json::json!({
        "message": &message[..end],
        "message_truncated": end != message.len(),
        "diagnostics_omitted": true,
        "original_record": "use the previous thread, turn and call identifiers",
        "live_operation_count": owner.get("live_operations")
            .and_then(Value::as_array).map_or(0, Vec::len),
    });
    for key in ["code", "execution_state", "dispatch_state", "effects", "retry_safe"] {
        if let Some(value) = owner.get(key) {
            summary[key] = value.clone();
        }
    }
    // Copy small actionable fields whole, never truncate recovery arguments.
    // An actual preflight refusal separately carries its owner's exact handles.
    for key in ["live_operations", "safe_next_actions", "field_errors"] {
        if let Some(value) = owner.get(key)
            && serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), value).is_ok()
        {
            summary[key] = value.clone();
            if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), &summary).is_err() {
                summary.as_object_mut().expect("summary is an object").remove(key);
            }
        }
    }

    let mut previous_view: serde_json::Map<String, Value> = previous.iter()
        .filter(|(key, _)| key.as_str() != "owner_failure")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    previous_view.insert("owner_failure".into(), summary);
    let mut view: serde_json::Map<String, Value> = fields.iter()
        .filter(|(key, _)| key.as_str() != "last_unsuccessful_attempt")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    view.insert("last_unsuccessful_attempt".into(), Value::Object(previous_view));
    Cow::Owned(Value::Object(view))
}

pub fn annotate_failure(failure: &mut ToolFailure, advisory: &Value) {
    let details = failure.details.get_or_insert_with(|| serde_json::json!({}));
    if !details.is_object() {
        *details = serde_json::json!({"owner_details": details.take()});
    }
    details["operation_history"] = retry_advice_for_delivery(advisory).into_owned();
}
