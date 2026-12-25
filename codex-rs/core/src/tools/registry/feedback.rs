//! What a PostToolUse verdict leaves on a completed call: its contexts and its feedback wrapper.

use std::time::Instant;

use crate::hook_runtime::post_tool_rejection_context_items;
use crate::hook_runtime::prepare_additional_context_items;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use codex_hooks::PostToolUseOutcome;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolOutputOutcome;
use serde_json::Value;

use super::AnyToolResult;
pub(crate) use crate::tools::registry::unavailable_delivery::model_delivery_unavailable_receipt;
use crate::tools::registry::host_notice::with_model_delivery_notice;
use crate::tools::registry::phase_timing::LifecyclePhase;
use crate::tools::registry::phase_timing::record_lifecycle_phase;
pub(super) use crate::tools::registry::unavailable_delivery::cell_recovery_receipt;

pub(super) struct PostToolUseFeedbackOutput {
    pub(super) original: Box<dyn ToolOutput>,
    pub(super) model_visible: FunctionToolOutput,
    pub(super) context_error: Option<String>,
    pub(super) accounting_error: Option<String>,
}

pub(super) async fn deliver_post_tool_use_outcome(
    invocation: &ToolInvocation,
    result: &mut AnyToolResult,
    outcome: PostToolUseOutcome,
) {
    let phase_started = Instant::now();
    let should_block = outcome.should_block;
    let additional_contexts = apply_post_tool_use_outcome(result, outcome);
    let contexts = if should_block {
        post_tool_rejection_context_items(additional_contexts)
    } else {
        prepare_additional_context_items(
            &invocation.session,
            &invocation.step_context.turn,
            additional_contexts,
        )
        .await
    };
    if matches!(&invocation.source, ToolCallSource::Direct) {
        invocation
            .step_context
            .turn
            .queue_post_tool_contexts(&invocation.call_id, contexts)
            .await;
    } else if !contexts.is_empty()
        && let Err(error) = invocation
            .session
            .record_conversation_items_ordered(&invocation.step_context.turn, &contexts)
            .await
    {
        let message = format!(
            "Tool completed; post-tool context publication failed: {error}. Stop continuation. Its effects remain applied; do not repeat the tool. Durable context recovery is unavailable."
        );
        result
            .code_mode_feedback
            .push(FunctionCallOutputContentItem::InputText {
                text: message.clone(),
            });
        result.result = Box::new(PostToolUseFeedbackOutput {
            original: std::mem::replace(
                &mut result.result,
                Box::new(FunctionToolOutput::from_text(String::new(), None)),
            ),
            model_visible: FunctionToolOutput::from_text(message.clone(), Some(true)),
            context_error: Some(message),
            accounting_error: None,
        });
    }
    record_lifecycle_phase(invocation, LifecyclePhase::AdditionalContext, phase_started);
}

fn apply_post_tool_use_outcome(
    result: &mut AnyToolResult,
    outcome: PostToolUseOutcome,
) -> Vec<String> {
    // A post hook observes a call whose side effects have already happened. Its
    // block decision cannot undo the call, so returning a failed tool result
    // would only invite the model to repeat the mutation. Deliver the rejecting
    // owner's verdict separately; do not accept its optional additional context.
    if outcome.should_block {
        let reason = outcome.feedback_message.unwrap_or_else(|| {
            "The PostToolUse hook rejected the result without a reason.".to_string()
        });
        return vec![format!(
            "PostToolUse rejected this result after the tool completed. Its effects have not been undone; do not repeat the operation merely because of this rejection. Resolve the hook's objection: {reason}"
        )];
    }
    if let Some(feedback_message) = outcome.feedback_message {
        let mut model_visible =
            FunctionToolOutput::from_text(feedback_message, /*success*/ None);
        result.code_mode_feedback.extend(model_visible.body.clone());
        // Preserve earlier runtime warnings for direct callers as well as
        // code mode; a later hook must not hide a failed durable effect commit.
        model_visible.body = result.code_mode_feedback.clone();
        result.result = Box::new(PostToolUseFeedbackOutput {
            original: std::mem::replace(
                &mut result.result,
                Box::new(FunctionToolOutput::from_text(String::new(), None)),
            ),
            model_visible,
            context_error: None,
            accounting_error: None,
        });
    }
    outcome.additional_contexts
}

impl ToolOutput for PostToolUseFeedbackOutput {
    fn tool_failure(&self) -> Option<codex_protocol::tool_failure::ToolFailure> {
        if self.accounting_error.is_some() || self.context_error.is_some() {
            None
        } else {
            self.original.tool_failure()
        }
    }

    fn allows_generic_artifact_retention(&self) -> bool {
        self.original.allows_generic_artifact_retention()
    }

    fn model_delivery_unavailable(&self) -> bool {
        self.original.model_delivery_unavailable()
    }

    fn code_mode_failure_is_error(&self) -> bool {
        self.accounting_error.is_some() || self.original.code_mode_failure_is_error()
    }

    fn model_delivery_notice(&self) -> Option<&str> {
        self.accounting_error
            .as_deref()
            .or_else(|| self.original.model_delivery_notice())
    }

    fn log_preview(&self) -> String {
        self.original.log_preview()
    }

    fn log_output_stats(&self) -> Option<(usize, usize)> {
        self.original.log_output_stats()
    }

    fn success_for_logging(&self) -> bool {
        self.accounting_error.is_none() && self.original.success_for_logging()
    }

    fn outcome_for_logging(&self) -> ToolOutputOutcome {
        if self.accounting_error.is_some() {
            ToolOutputOutcome::Failure
        } else {
            self.original.outcome_for_logging()
        }
    }

    fn outcome_context(&self) -> codex_tools::ToolOutputOutcomeContext {
        if self.accounting_error.is_some() {
            codex_tools::ToolOutputOutcomeContext::new(ToolOutputOutcome::Failure)
        } else {
            self.original.outcome_context()
        }
    }

    fn requires_canonical_artifact(&self) -> bool {
        self.original.requires_canonical_artifact()
    }

    fn sampling_request_signal(&self) -> Option<Value> {
        let mut signal = self.original.sampling_request_signal();
        if let Some(error) = &self.context_error {
            signal.get_or_insert_with(|| serde_json::json!({}))["post_tool_context_error"] =
                Value::String(error.clone());
        }
        if let Some(error) = &self.accounting_error {
            signal.get_or_insert_with(|| serde_json::json!({}))["required_accounting_error"] =
                Value::String(error.clone());
        }
        signal
    }

    fn deterministic_continuation_receipts(
        &self,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        self.original.deterministic_continuation_receipts()
    }

    fn deterministic_continuation_owner_key(&self) -> Option<String> {
        self.original.deterministic_continuation_owner_key()
    }

    fn deterministic_continuation_content(&self) -> Vec<Value> {
        self.original.deterministic_continuation_content()
    }

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        let mut metadata = self.original.projection_metadata()?;
        if let Some(feedback) = self.model_visible.projection_metadata() {
            // Typed projection uses fragments instead of spillable_text. Give
            // hook feedback the same diagnostic priority there, without
            // changing canonical tool bytes or the separate nested feedback.
            if !metadata.fragments.is_empty() {
                metadata.fragments.extend(feedback.spillable_text.iter().map(|text| {
                    codex_tools::ToolOutputProjectionFragment::new(
                        codex_tools::ToolOutputProjectionFragmentKind::ErrorOrDiagnostic,
                        format!("PostToolUse feedback: {text}"),
                    )
                }));
            }
            metadata.spillable_text.extend(feedback.spillable_text);
        }
        Some(metadata)
    }

    fn canonical_result(&self, payload: &ToolPayload) -> Option<CanonicalToolResult> {
        self.original.canonical_result(payload)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        let mut response = self.original.to_response_item(call_id, payload);
        if let ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } = &mut response
        {
            match &mut output.body {
                FunctionCallOutputBody::Text(text) => {
                    for item in &self.model_visible.body {
                        if let FunctionCallOutputContentItem::InputText { text: feedback } = item {
                            text.push_str(if self.accounting_error.is_some() {
                                "\n\nHost settlement: "
                            } else {
                                "\n\nPostToolUse feedback: "
                            });
                            text.push_str(feedback);
                        }
                    }
                }
                FunctionCallOutputBody::ContentItems(items) => {
                    items.extend(self.model_visible.body.clone());
                }
            }
        }
        if matches!(&response, ResponseInputItem::McpToolCallOutput { .. }) {
            with_model_delivery_notice(response, self.model_delivery_notice())
        } else {
            response
        }
    }

    fn code_mode_result(&self, payload: &ToolPayload) -> Value {
        self.original.code_mode_result(payload)
    }

    fn code_mode_result_with_budget(&self, payload: &ToolPayload, budget: usize) -> Value {
        self.original.code_mode_result_with_budget(payload, budget)
    }
}
