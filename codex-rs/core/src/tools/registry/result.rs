//! The settled result of one dispatched call, with its response, signal and continuation accessors.

use crate::session::turn_execution::PendingOwnerDrainedContinuation;
use crate::tools::context::ToolPayload;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_tools::ToolOutputOutcome;
use serde_json::Value;

use crate::tools::registry::host_notice::with_model_delivery_notice;
use crate::tools::registry::host_notice::with_operation_history_notice;
use super::ModelToolProjection;
use super::output_projection::valid_owner_drained_receipt;
use super::precomputed_projection_source_dependencies;
use crate::tools::context::ToolOutput;

impl AnyToolResult {
    pub(crate) fn new(call_id: String, payload: ToolPayload, result: Box<dyn codex_tools::ToolOutput>) -> Self {
        Self {
            call_id,
            payload,
            result,
            model_projection: None,
            source_dependencies: None,
            code_mode_feedback: Vec::new(),
            operation_history: None,
            workspace_source_invalidated: false,
            provider_read_offer_eligible: false,
        }
    }

    pub(super) fn install_model_projection(
        &mut self,
        model_projection: Option<ModelToolProjection>,
        source_dependencies_override: Option<
            std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
        >,
    ) {
        self.source_dependencies = source_dependencies_override
            .or_else(|| {
                model_projection
                    .as_ref()
                    .map(|projection| projection.source_dependencies.clone())
            })
            .or_else(precomputed_projection_source_dependencies);
        self.model_projection = model_projection;
    }

    pub(crate) fn response(&self) -> ResponseInputItem {
        with_operation_history_notice(
            self.response_before_operation_history(),
            self.operation_history.as_ref(),
        )
    }

    pub(crate) fn cell_output_starved(&self) -> bool {
        self.model_projection.as_ref().is_some_and(ModelToolProjection::cell_output_starved)
    }

    pub(crate) fn take_cell_recovery_receipt(&mut self) -> Option<codex_protocol::models::ResponseItem> {
        self.model_projection.as_mut()?.deferred_cell_recovery.take()
    }

    pub(crate) fn response_before_operation_history(&self) -> ResponseInputItem {
        if let Some(projection) = self.model_projection.as_ref() {
            with_model_delivery_notice(
                projection.response(),
                self.result.model_delivery_notice(),
            )
        } else {
            self.result.to_response_item(&self.call_id, &self.payload)
        }
    }

    pub(crate) fn success_for_logging(&self) -> bool {
        self.result.success_for_logging()
    }

    pub(crate) fn outcome_for_logging(&self) -> ToolOutputOutcome {
        self.result.outcome_for_logging()
    }

    pub(crate) fn outcome_context(&self) -> codex_tools::ToolOutputOutcomeContext {
        self.result.outcome_context()
    }

    pub(crate) fn sampling_request_signal(&self) -> Option<serde_json::Value> {
        let mut signal = self.result.sampling_request_signal();
        if matches!(self.outcome_for_logging(), ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut) {
            let signal = signal.get_or_insert_with(|| serde_json::json!({}));
            let fingerprint = self.operation_history.as_ref()
                .and_then(|history| history.pointer("/instance/fingerprint"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("tool_failure.unclassified_instance.{}", self.call_id));
            signal["failure_signature"] = serde_json::json!(fingerprint);
        }
        let mut signal = signal?;
        if signal.get("command_evidence") != Some(&Value::Bool(true))
            || self.outcome_for_logging() != ToolOutputOutcome::Success
        {
            return Some(signal);
        }
        // Admission/dispatch owns these dependencies, including repaired commands.
        // Text equality without provenance cannot establish cross-tool equivalence.
        let Some(dependencies) = self
            .source_dependencies
            .as_ref()
            .filter(|set| !set.is_empty())
        else {
            // Unknown provenance prevents cross-action reuse, not progress.
            // The collector binds unscoped evidence to its action identity.
            return Some(signal);
        };
        let ToolPayload::Function { arguments } = &self.payload else {
            return Some(signal);
        };
        let arguments: Value = serde_json::from_str(arguments).ok()?;
        let identity = signal.get("semantic_evidence")?.clone();
        let mut scope = serde_json::json!({"dependencies": dependencies});
        // Dependencies identify sources, not which query/selection was observed.
        // Preserve that distinction even when two queries return identical text.
        // Only the command-field alias differs between the two shell routes;
        // output limits and observation deadlines do not create coverage.
        let mut operation = serde_json::Map::new();
        for key in ["program", "args", "script_body", "shell", "login", "tty"] {
            if let Some(value) = arguments.get(key) {
                operation.insert(key.to_string(), value.clone());
            }
        }
        if let Some(command) = arguments.get("cmd").or_else(|| arguments.get("command")) {
            operation.insert("command".to_string(), command.clone());
        }
        scope["operation"] = Value::Object(operation);
        signal["semantic_evidence"] = serde_json::json!({
            "source": "workspace-command",
            "scope": scope,
            "identity": identity,
        });
        Some(signal)
    }

    pub(crate) fn requires_canonical_artifact(&self) -> bool {
        self.result.requires_canonical_artifact()
    }

    /// Dispatcher-authenticated identity of retained canonical output. Storage
    /// alone does not imply unread evidence; the cell compares delivered coverage.
    pub(crate) fn canonical_delivery_artifact(&self) -> Option<(String, String, u64)> {
        let candidate = self.model_projection.as_ref()?.candidate.as_ref()?;
        Some((
            candidate.artifact_id.clone(),
            candidate.artifact_sha256.clone(),
            candidate.artifact_bytes,
        ))
    }

    pub(crate) fn projected_source_dependencies(
        &self,
    ) -> Option<&std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>> {
        self.source_dependencies.as_ref()
    }

    pub(crate) fn take_code_mode_feedback(&mut self) -> Vec<FunctionCallOutputContentItem> {
        std::mem::take(&mut self.code_mode_feedback)
    }

    pub(crate) fn deterministic_continuation_receipts(
        &self,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        let mut receipts = self.result.deterministic_continuation_receipts();
        if let Some(receipt) = self
            .model_projection
            .as_ref()
            .and_then(|projection| projection.deterministic_continuation_receipt.clone())
        {
            receipts.push(receipt);
        }
        receipts
    }

    pub(crate) fn intrinsic_deterministic_continuation_receipts(
        &self,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        let owner_drained_identity = self
            .owner_drained_continuation()
            .and_then(|continuation| continuation.receipt.runtime_identity());
        self.result
            .deterministic_continuation_receipts()
            .into_iter()
            .filter(|receipt| {
                owner_drained_identity
                    .as_ref()
                    .is_none_or(|identity| receipt.runtime_identity().as_ref() != Some(identity))
            })
            .collect()
    }

    pub(crate) fn deterministic_continuation_owner_key(&self) -> Option<String> {
        self.result.deterministic_continuation_owner_key()
    }

    pub(crate) fn owner_drained_continuation(&self) -> Option<PendingOwnerDrainedContinuation> {
        let result_content = self.result.deterministic_continuation_content();
        if !result_content.is_empty() {
            let mut receipts = self
                .result
                .deterministic_continuation_receipts()
                .into_iter();
            let receipt = receipts.next()?;
            if receipts.next().is_none() && valid_owner_drained_receipt(&receipt) {
                return Some(PendingOwnerDrainedContinuation {
                    preserved_content: result_content,
                    receipt,
                });
            }
        }
        let projection = self.model_projection.as_ref()?;
        let receipt = projection.deterministic_continuation_receipt.clone()?;
        if !valid_owner_drained_receipt(&receipt) {
            return None;
        }
        Some(PendingOwnerDrainedContinuation {
            preserved_content: (!projection.deterministic_continuation_content.is_empty())
                .then(|| projection.deterministic_continuation_content.clone())?,
            receipt,
        })
    }

    pub(crate) fn merge_owner_drained_continuations(
        &mut self,
        continuations: Vec<PendingOwnerDrainedContinuation>,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        self.model_projection
            .as_mut()
            .map_or_else(Vec::new, |projection| {
                projection.merge_owner_drained_continuations(continuations)
            })
    }

    pub(crate) fn into_response(self) -> ResponseInputItem {
        let response = if let Some(projection) = self.model_projection {
            with_model_delivery_notice(projection.into_response(), self.result.model_delivery_notice())
        } else {
            self.result.to_response_item(&self.call_id, &self.payload)
        };
        with_operation_history_notice(response, self.operation_history.as_ref())
    }


    pub(crate) fn code_mode_result_with_budget(
        self,
        budget: usize,
    ) -> (serde_json::Value, Option<serde_json::Value>) {
        (
            self.result.code_mode_result_with_budget(&self.payload, budget),
            self.operation_history.map(|history| {
                let projected = match crate::tools::operation_history::retry_advice_for_delivery(&history) {
                    std::borrow::Cow::Borrowed(_) => None,
                    std::borrow::Cow::Owned(view) => Some(view),
                };
                projected.unwrap_or(history)
            }),
        )
    }

    pub(crate) fn code_mode_failure_is_error(&self) -> bool {
        self.result.code_mode_failure_is_error()
    }
}

pub(crate) struct AnyToolResult {
    pub(crate) call_id: String,
    pub(crate) payload: ToolPayload,
    pub(crate) result: Box<dyn ToolOutput>,
    pub(crate) model_projection: Option<ModelToolProjection>,
    pub(crate) source_dependencies:
        Option<std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>>,
    pub(crate) code_mode_feedback: Vec<FunctionCallOutputContentItem>,
    pub(crate) operation_history: Option<Value>,
    pub(crate) workspace_source_invalidated: bool,
    pub(crate) provider_read_offer_eligible: bool,
}
