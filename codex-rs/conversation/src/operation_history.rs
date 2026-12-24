//! Persisted operation-attempt records and pure retry advice; capture remains in core.
mod journal;

pub(crate) use journal::OperationAttempts;

use std::borrow::Cow;
use std::sync::Arc;
use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode};
use codex_tools::ToolOutputOutcome;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Older and future journal labels round-trip without counting as a known outcome.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged, from = "String")]
enum AttemptOutcome {
    Known(ToolOutputOutcome),
    Other(String),
}

impl From<String> for AttemptOutcome {
    fn from(label: String) -> Self {
        let wire = serde::de::value::StrDeserializer::<serde::de::value::Error>::new(&label);
        match ToolOutputOutcome::deserialize(wire) {
            Ok(outcome) => Self::Known(outcome),
            Err(_) => Self::Other(label),
        }
    }
}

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
    outcome: AttemptOutcome,
    failure_code: Option<ToolFailureCode>,
    fingerprint: Option<String>,
    original_failure: Option<ToolFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_failure_preview: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archived_original: Option<ArchivedOperationAttempt>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    handler_not_started: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    observation_only: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    native_spawn: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process_collection: Option<ProcessCollection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_resolution: Option<ProcessResolution>,
    #[serde(skip)]
    persistence_unavailable: bool,
    #[serde(skip)]
    pub recovery_deferred: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ProcessCollection {
    handle_digest: String,
    exit_code: i32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ProcessResolution {
    collector_call_id: String,
    exit_code: i32,
}

/// Private tool-history storage, not a model-visible tool-output handle.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ArchivedOperationAttempt {
    pub offset: u64,
    pub bytes: u64,
    pub sha256: String,
}

impl ArchivedOperationAttempt {
    pub(crate) fn end(&self) -> Option<u64> {
        self.offset.checked_add(self.bytes)
    }
}

impl OperationAttempt {
    pub(crate) fn model_call_id(&self) -> &str {
        self.source["parent_call_id"].as_str().unwrap_or(&self.call_id)
    }

    pub(crate) fn archived_original(&self) -> Option<&ArchivedOperationAttempt> {
        self.archived_original.as_ref()
    }

    pub(crate) fn needs_archive(&self) -> bool {
        const INLINE_OPERATION_ATTEMPT_BYTES: usize = 1024;
        self.archived_original.is_none()
            && serde_json::to_writer(Remaining(INLINE_OPERATION_ATTEMPT_BYTES), self).is_err()
    }

    pub(crate) fn archive(&mut self, original: ArchivedOperationAttempt) {
        self.archived_original = Some(original);
        self.parameters = None;
        // Replay needs typed execution/effect state and exact owner
        // continuations, not the complete provider diagnostic.
        let keep_exact_recovery = self.requires_owner_recovery();
        self.owner_failure_preview = self.original_failure.as_ref().map(bounded_owner_failure);
        if keep_exact_recovery {
            if let Some(failure) = self.original_failure.as_mut() {
                failure.message.clear();
                failure.field_errors.clear();
                failure.details = None;
            }
        } else {
            self.original_failure = None;
        }
    }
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
            outcome: AttemptOutcome::Other("unknown".into()), failure_code: None, fingerprint: None,
            original_failure: None,
            owner_failure_preview: None,
            archived_original: None,
            handler_not_started: false,
            observation_only: false,
            native_spawn: false,
            process_collection: None,
            owner_resolution: None,
            persistence_unavailable: false,
            recovery_deferred: false,
        }
    }

    pub fn settle_outcome(&mut self, outcome: ToolOutputOutcome, failure: Option<ToolFailure>) {
        self.outcome = AttemptOutcome::Known(outcome);
        if let Some(failure) = failure { self.record_failure(failure); }
    }
    fn unsuccessful(&self) -> bool {
        match self.outcome {
            AttemptOutcome::Known(ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut) => true,
            AttemptOutcome::Known(ToolOutputOutcome::Success | ToolOutputOutcome::Skipped | ToolOutputOutcome::Yielded)
            | AttemptOutcome::Other(_) => false,
        }
    }

    pub fn mark_requested_input(&mut self) {
        self.effective_input_known = false;
    }

    pub fn mark_handler_not_started(&mut self) {
        self.handler_not_started = true;
    }

    pub fn mark_observation_only(&mut self) {
        self.observation_only = true;
    }

    // The registry knows the owner; a tool's public namespace and leaf alone
    // cannot distinguish native collaboration from an external registration.
    pub fn mark_native_spawn(&mut self) {
        self.native_spawn = true;
    }

    // Set only by the native dispatch adapter, not from a model assertion.
    pub fn record_process_collection(&mut self, handle_digest: String, exit_code: i32) {
        self.process_collection = Some(ProcessCollection { handle_digest, exit_code });
    }

    pub(crate) fn has_process_collection(&self) -> bool {
        self.process_collection.is_some()
    }

    pub fn mark_persistence_unavailable(&mut self) {
        self.persistence_unavailable = true;
    }

    pub fn owner_effects(&self) -> Option<codex_protocol::tool_failure::ToolEffectsState> {
        self.original_failure.as_ref().map(|failure| failure.effects).or_else(|| {
            // Archiving a settled failure releases its full diagnostic, not
            // the owner's effect classification retained in the preview.
            let effects = self.owner_failure_preview.as_ref()?.get("effects")?;
            serde_json::from_value(effects.clone()).ok()
        })
    }

    pub fn owner_continuation_count(&self) -> usize {
        self.original_failure.as_ref().map_or(0, |failure| failure.live_operations.len())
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

    fn requires_owner_recovery(&self) -> bool {
        !self.handler_not_started && self.owner_resolution.is_none()
            && self.unsuccessful() && self.original_failure.as_ref().is_some_and(|failure| {
            let admission_refused = self.native_spawn
                && failure.dispatch_state
                    == Some(codex_protocol::tool_failure::ToolDispatchState::NotAdmitted)
                && failure.execution_state == codex_protocol::tool_failure::ToolExecutionState::Completed
                && failure.code == ToolFailureCode::Failed
                && failure.live_operations.is_empty();
            // A stale validation root refused before launch. Checkpoint
            // housekeeping may be uncertain but there is no command owner
            // to recover. A later submission still needs fresh admission.
            let validation_refused = self.strategy.namespace.is_none()
                && self.strategy.name == "exec_command"
                && failure.code == ToolFailureCode::StaleInput
                && failure.dispatch_state == Some(codex_protocol::tool_failure::ToolDispatchState::NotAdmitted)
                && failure.execution_state == codex_protocol::tool_failure::ToolExecutionState::NotStarted
                && failure.live_operations.is_empty();
            // The native process owner already refuses a replacement while
            // a matching managed build is pending. This result did not launch
            // anything. A permanent generic fence would mask that owner's
            // release once collection retires the handle.
            let managed_build_refused = self.strategy.namespace.is_none()
                && self.strategy.name == "exec_command"
                && failure.code == ToolFailureCode::RequiredOperationBlocked
                && failure.execution_state == codex_protocol::tool_failure::ToolExecutionState::NotStarted
                && failure.effects == codex_protocol::tool_failure::ToolEffectsState::None
                && !failure.live_operations.is_empty()
                && failure.live_operations.iter().all(|handle| handle.process_interaction_arguments().is_some());
            // These admission refusals do not duplicate a launch. This is not
            // permission to skip current gates.
            !admission_refused && !validation_refused && !managed_build_refused
                && (failure.effects == codex_protocol::tool_failure::ToolEffectsState::Unknown
                || failure.execution_state == codex_protocol::tool_failure::ToolExecutionState::Unknown
                || !failure.live_operations.is_empty())
        })
    }

    /// Reuse the original owner's recovery, not a generic retry prohibition.
    /// Transient, settled no-effects failures remain eligible for retry.
    pub fn recovery_preflight(&mut self, advisory: &OperationAttemptAdvisory) -> Option<ToolFailure> {
        let owner = advisory.pending_recovery.as_ref()?.original_failure.as_ref()?;
        // Repeating an owner-issued continuation is recovery, not a replacement
        // launch. Compare the verified handle's arguments, not diagnostic text.
        if owner.live_operations.iter().any(|handle| {
            let arguments = if self.strategy.namespace.is_none() && self.strategy.name == "write_stdin" {
                handle.process_interaction_arguments()
            } else {
                (self.strategy.to_string() == handle.tool).then_some(&handle.arguments)
            };
            arguments.is_some_and(|arguments| self.parameters.as_ref().is_some_and(|parameters| {
                parameters["kind"] == "function" && &parameters["arguments"] == arguments
            }))
        }) {
            return None;
        }
        let mut failure = ToolFailure::no_effects(ToolFailureCode::UncertainEffects,
            "Retry was not started: recover the originating invocation's uncertain effects or live operation first.");
        failure.safe_next_actions.clone_from(&owner.safe_next_actions);
        failure.live_operations.clone_from(&owner.live_operations);
        failure.details = Some(serde_json::json!({
            "retry_path_preflight": true,
            "prior_effects": owner.effects,
            "operation_history": advisory.delivery,
        }));
        self.recovery_deferred = true;
        Some(failure)
    }
}


/// The dispatch owner keeps exact continuation arguments separate from the
/// bounded model-facing view. Only the archive persists the original failure.
pub struct OperationAttemptAdvisory {
    pub delivery: Value,
    pending_recovery: Option<Arc<OperationAttempt>>,
}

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

fn owner_failure_summary(message: &str, live_operation_count: usize) -> Value {
    // Even if every byte needs JSON escaping, this prefix fits the envelope.
    let end = message.floor_char_boundary(message.len().min(192));
    serde_json::json!({
        "message": &message[..end],
        "message_truncated": end != message.len(),
        "diagnostics_omitted": true,
        "original_record": "use the previous thread, turn and call identifiers",
        "live_operation_count": live_operation_count,
    })
}

fn bounded_owner_failure(owner: &ToolFailure) -> Value {
    if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), owner).is_ok() {
        return serde_json::json!(owner);
    }
    let mut summary = owner_failure_summary(&owner.message, owner.live_operations.len());
    summary["code"] = serde_json::json!(owner.code);
    summary["execution_state"] = serde_json::json!(owner.execution_state);
    summary["effects"] = serde_json::json!(owner.effects);
    summary["retry_safe"] = serde_json::json!(owner.retry_safe);
    if let Some(dispatch_state) = owner.dispatch_state {
        summary["dispatch_state"] = serde_json::json!(dispatch_state);
    }
    insert_small_field(&mut summary, "live_operations", &owner.live_operations);
    insert_small_field(&mut summary, "safe_next_actions", &owner.safe_next_actions);
    if !owner.field_errors.is_empty() {
        insert_small_field(&mut summary, "field_errors", &owner.field_errors);
    }
    summary
}

fn insert_small_field(summary: &mut Value, key: &str, value: &impl Serialize) {
    if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), value).is_ok() {
        summary[key] = serde_json::json!(value);
        if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), &*summary).is_err() {
            summary.as_object_mut().unwrap_or_else(|| unreachable!("summary is an object")).remove(key);
        }
    }
}

/// Bound legacy or externally acquired advisory JSON before model delivery.
pub fn retry_advice_for_delivery(advisory: &Value) -> Cow<'_, Value> {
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
    let live_operation_count = owner.get("live_operations")
        .and_then(Value::as_array).map_or(0, Vec::len);
    let mut summary = owner_failure_summary(message, live_operation_count);
    for key in ["code", "execution_state", "dispatch_state", "effects", "retry_safe"] {
        if let Some(value) = owner.get(key) {
            summary[key] = value.clone();
        }
    }
    // Copy small actionable fields whole, never truncate recovery arguments.
    // An actual preflight refusal separately carries its owner's exact handles.
    for key in ["live_operations", "safe_next_actions", "field_errors"] {
        if let Some(value) = owner.get(key) {
            insert_small_field(&mut summary, key, value);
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
