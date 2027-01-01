//! Persisted operation-attempt records and pure retry advice; capture remains in core.
mod delivery;
mod journal;
pub(crate) mod worker_read;

pub(crate) use journal::OperationAttempts;

use std::sync::Arc;
use codex_protocol::tool_failure::{ToolDispatchState, ToolEffectsState, ToolExecutionState};
use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode};
use codex_tools::ToolOutputOutcome;
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub use delivery::annotate_failure;
pub use delivery::retry_advice;
use delivery::bounded_owner_failure;

const RETRY_NOT_STARTED: &str =
    "Retry was not started: recover the originating invocation's uncertain effects or live operation first.";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
enum AttemptOutcome {
    Known(ToolOutputOutcome),
    Unsettled(UnsettledOutcome),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum UnsettledOutcome {
    Unknown,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_recovery_revision: Option<String>,
    effective_input_known: bool,
    parameters: Option<Value>,
    configuration_revision: String,
    observed_state_revision: String,
    outcome: AttemptOutcome,
    failure_code: Option<ToolFailureCode>,
    fingerprint: Option<String>,
    original_failure: Option<ToolFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_failure_preview: Option<Value>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_observation: Option<Arc<worker_read::WorkerObservation>>,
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

impl OperationAttempt {
    pub(crate) fn model_call_id(&self) -> &str {
        self.source["parent_call_id"].as_str().unwrap_or(&self.call_id)
    }

    /// A shortened record that had a failure keeps its preview.
    fn is_shortened(&self) -> bool {
        self.owner_failure_preview.is_some()
    }

    /// Reduces a large record to what retry advice needs. The rollout has the exact call
    /// and its output.
    pub fn shorten_if_large(&mut self) {
        const INLINE_OPERATION_ATTEMPT_BYTES: usize = 1024;
        if self.is_shortened()
            || (self.parameters.is_none() && self.original_failure.is_none())
            || serde_json::to_writer(Remaining(INLINE_OPERATION_ATTEMPT_BYTES), &*self).is_ok()
        {
            return;
        }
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
            native_recovery_revision: None,
            parameters: input.parameters,
            configuration_revision: input.configuration_revision, observed_state_revision: input.observed_state_revision,
            outcome: AttemptOutcome::Unsettled(UnsettledOutcome::Unknown), failure_code: None, fingerprint: None,
            original_failure: None,
            owner_failure_preview: None,
            handler_not_started: false,
            observation_only: false,
            native_spawn: false,
            process_collection: None,
            owner_resolution: None,
            worker_observation: None,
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
            | AttemptOutcome::Unsettled(_) => false,
        }
    }

    /// The registry established that this is native exec, not an external tool
    /// with a similar name. Keep the exact input for diagnostics and replay.
    pub fn mark_native_command(&mut self) {
        let Some(mut launch) = self.parameters.clone().filter(|value| value["kind"] == "function") else {
            return;
        };
        let Some(args) = launch["arguments"].as_object_mut() else {
            return;
        };
        let direct = args.contains_key("program");
        args.retain(|name, value| match name.as_str() {
            "yield_time_ms" | "max_output_tokens" | "quiet_on_success" | "artifact_only_on_success" => false,
            "tty" | "pipe_stdin" => value.as_bool() != Some(false),
            "login" if direct => value.as_bool() != Some(false),
            "env" => !value.as_object().is_some_and(serde_json::Map::is_empty),
            "args" if direct => !value.as_array().is_some_and(Vec::is_empty),
            _ => true,
        });
        self.native_recovery_revision = Some(digest(launch));
    }

    fn permits_declared_repeat(&self, next: &Self) -> bool {
        self.configuration_revision == next.configuration_revision
            && self.original_failure.as_ref().is_some_and(|owner| {
                owner.retry_safe
                    && owner.effects != ToolEffectsState::Unknown
                    && owner.live_operations.is_empty()
            })
    }

    pub fn mark_requested_input(&mut self) {
        self.effective_input_known = false;
    }

    pub fn mark_handler_not_started(&mut self) {
        self.handler_not_started = true;
    }

    /// The call only reads or checks, as its owner proved. It can always be repeated.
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

    pub fn owner_effects(&self) -> Option<ToolEffectsState> {
        self.original_failure.as_ref().map(|failure| failure.effects).or_else(|| {
            // Shortening a settled failure releases its full diagnostic, not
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
        // These coarse categories do not establish a cause. Keep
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

    /// Whether this attempt may have left something behind that only its owner can settle.
    fn requires_owner_recovery(&self) -> bool {
        !self.handler_not_started && !self.observation_only && self.owner_resolution.is_none()
            && self.unsuccessful() && self.original_failure.as_ref().is_some_and(|failure| {
            // The live operations of a call that never started are other calls. Their
            // owner decides again on every attempt; a permanent fence here would mask
            // that the handle has been collected or the input can be sent now.
            let left_nothing = failure.effects == ToolEffectsState::None
                && (failure.execution_state == ToolExecutionState::NotStarted || failure.live_operations.is_empty());
            // A spawn that its owner did not admit is no launch either.
            let admission_refused = self.native_spawn
                && failure.dispatch_state == Some(ToolDispatchState::NotAdmitted)
                && failure.execution_state == ToolExecutionState::Completed
                && failure.code == ToolFailureCode::Failed
                && failure.live_operations.is_empty();
            !left_nothing && !admission_refused
                && (failure.effects == ToolEffectsState::Unknown
                || failure.execution_state == ToolExecutionState::Unknown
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
            RETRY_NOT_STARTED);
        failure.safe_next_actions.clone_from(&owner.safe_next_actions);
        failure.live_operations.clone_from(&owner.live_operations);
        annotate_failure(&mut failure, &advisory.record);
        self.recovery_deferred = true;
        Some(failure)
    }
}

/// The dispatch owner keeps exact continuation arguments separate from the
/// bounded record. Only the rollout keeps the complete original failure.
pub struct OperationAttemptAdvisory {
    /// The attempt and what came before it. A model reads `retry_advice` of it.
    pub record: Value,
    pending_recovery: Option<Arc<OperationAttempt>>,
}

impl OperationAttemptAdvisory {
    pub fn permits_declared_repeat(&self, next: &OperationAttempt) -> bool {
        next.native_recovery_revision.is_some()
            && self.pending_recovery.as_ref().is_some_and(|owner| owner.permits_declared_repeat(next))
    }
}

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
