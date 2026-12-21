use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_utils_output_truncation::approx_token_count;
use crate::session::turn_execution::PendingOwnerDrainedContinuation;
use serde_json::Value;
use std::sync::Arc;
use super::recovery::drained_content_survived;
use super::rendering::BoundedModelProjection;
use super::rendering::project_borrowed_response_item;
use super::rendering::projected_response_item;
use super::rendering::render_projection_with_exact_metrics;

pub(crate) struct ModelToolProjection {
    pub(super) original_response: ResponseInputItem,
    pub(super) bounded: BoundedModelProjection,
    pub(super) passthrough_response: bool,
    pub(super) preserve_non_text_content: bool,
    pub(in crate::tools::registry) candidate: Option<crate::tool_history::ToolHistoryCandidate>,
    pub(in crate::tools::registry) projected_tokens: u64,
    pub(in crate::tools::registry) canonical_bytes: u64,
    pub(in crate::tools::registry) canonical_sha256: String,
    pub(in crate::tools::registry) canonical_tokens: u64,
    pub(in crate::tools::registry) model_bytes: u64,
    pub(in crate::tools::registry) artifact_created: bool,
    pub(in crate::tools::registry) artifact_reused: bool,
    pub(in crate::tools::registry) projection_truncated: bool,
    pub(in crate::tools::registry) omitted_sections: u64,
    pub(in crate::tools::registry) deterministic_continuation_receipt: Option<TurnTimingDeterministicContinuationReceipt>,
    pub(in crate::tools::registry) deterministic_continuation_content: Vec<Value>,
    pub(in crate::tools::registry) source_dependencies: std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
    pub(super) applied_token_limit: usize,
    pub(super) cell_token_limit: Option<usize>,
    /// A clipped cell whose text budget could not carry exact recovery instructions.
    pub(in crate::tools::registry) deferred_cell_recovery: Option<codex_protocol::models::ResponseItem>,
    pub(super) response_non_text_tokens: usize,
    pub(super) response_non_text_bytes: usize,
}

impl ModelToolProjection {
    /// Only the final cell projection knows whether a recovery notice
    /// could have fit. A tiny caller request is not a physical constraint.
    pub(in crate::tools::registry) fn cell_output_starved(&self) -> bool {
        self.projection_truncated && self.cell_token_limit.is_some_and(|limit| {
            limit < crate::tools::code_mode::CELL_RECOVERY_NOTICE_RESERVE_TOKENS
        })
    }

    pub(in crate::tools::registry) fn response(&self) -> ResponseInputItem {
        if self.passthrough_response {
            return self.original_response.clone();
        }
        project_borrowed_response_item(
            &self.original_response,
            self.bounded.rendered().to_string(),
            self.preserve_non_text_content,
        )
    }

    pub(in crate::tools::registry) fn into_response(self) -> ResponseInputItem {
        if self.passthrough_response {
            return self.original_response;
        }
        projected_response_item(
            self.original_response,
            self.bounded.into_rendered(),
            self.preserve_non_text_content,
        )
    }

    pub(in crate::tools::registry) fn merge_owner_drained_continuations(
        &mut self,
        continuations: Vec<PendingOwnerDrainedContinuation>,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        if continuations.is_empty() {
            return Vec::new();
        }
        let mut identity_counts = std::collections::HashMap::new();
        for continuation in &continuations {
            if valid_owner_drained_receipt(&continuation.receipt)
                && let Some(identity) = continuation.receipt.runtime_identity()
            {
                *identity_counts.entry(identity).or_insert(0_usize) += 1;
            }
        }
        let mut identities = std::collections::HashSet::with_capacity(continuations.len());
        let Some(mut envelope) = self.bounded.envelope().cloned() else {
            return Vec::new();
        };
        let available = self.applied_token_limit.saturating_sub(self.response_non_text_tokens);
        let mut bounded = self.bounded.clone();
        let mut accepted = Vec::new();
        for continuation in continuations {
            if !valid_owner_drained_receipt(&continuation.receipt)
                || !continuation
                    .receipt
                    .runtime_identity()
                    .is_some_and(|identity| {
                        identity_counts.get(&identity) == Some(&1) && identities.insert(identity)
                    })
            {
                continue;
            }
            let mut candidate = envelope.clone();
            let mut preserved = candidate.result["preserved_content"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let preserved_start = preserved.len();
            preserved.extend(continuation.preserved_content.iter().cloned());
            candidate.result["preserved_content"] = Value::Array(preserved);
            // Equal bytes do not establish provenance: the cell may have
            // printed the same text independently of the structured read.
            // Retrying with truncated or empty selected_text can silently
            // evict a live cell handle, a failure or the user's computed
            // result. Only acknowledge a drain that fits beside the intact
            // packet and all previously accepted siblings.
            if let Some(rendered) = render_projection_with_exact_metrics(&mut candidate)
                && candidate.model_approximate_tokens <= available as u64
                && self.cell_token_limit.is_none_or(|cap|
                    codex_utils_output_truncation::model_token_count_capped(&rendered, cap) <= cap)
                && drained_content_survived(
                    &candidate,
                    preserved_start,
                    &continuation.preserved_content,
                )
            {
                envelope = candidate;
                bounded = BoundedModelProjection::Envelope {
                    envelope: Box::new(envelope.clone()),
                    rendered,
                };
                accepted.push(continuation.receipt);
            }
        }
        if accepted.is_empty() {
            return accepted;
        }
        self.bounded = bounded;
        let rendered = self.bounded.rendered().to_string();
        self.projected_tokens = approx_token_count(&rendered).saturating_add(self.response_non_text_tokens) as u64;
        self.model_bytes = rendered.len().saturating_add(self.response_non_text_bytes) as u64;
        if let Some(candidate) = &mut self.candidate {
            candidate.bounded_model_output = Arc::new(rendered);
        }
        accepted
    }
}

pub(in crate::tools::registry) fn valid_owner_drained_receipt(receipt: &TurnTimingDeterministicContinuationReceipt) -> bool {
    !receipt.resource_identity_hash.is_empty()
        && !receipt.state_revision.is_empty()
        && receipt.runtime_identity().is_some()
        && receipt.suppressed_continuation_count > 0
}

pub(in crate::tools::registry) fn history_output_text(response: &ResponseInputItem) -> Option<String> {
    match response {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => {
            history_output_body_text(&output.body)
        }
        ResponseInputItem::McpToolCallOutput { output, .. } => {
            history_output_body_text(&output.as_function_call_output_payload().body)
        }
        _ => None,
    }
}

fn single_function_text(items: &[FunctionCallOutputContentItem]) -> Option<&str> {
    let mut texts = items.iter().filter_map(|item| match item {
        FunctionCallOutputContentItem::InputText { text } => Some(text.as_str()),
        FunctionCallOutputContentItem::InputImage { .. }
        | FunctionCallOutputContentItem::EncryptedContent { .. } => None,
    });
    let text = texts.next()?;
    texts.next().is_none().then_some(text)
}

fn history_output_body_text(body: &FunctionCallOutputBody) -> Option<String> {
    match body {
        FunctionCallOutputBody::Text(text) => Some(text.clone()),
        FunctionCallOutputBody::ContentItems(items) => {
            single_function_text(items).map(str::to_string)
        }
    }
}

pub(in crate::tools::registry) fn consolidated_history_output_text(response: &ResponseInputItem) -> String {
    let mcp_body;
    let body = match response {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => &output.body,
        ResponseInputItem::McpToolCallOutput { output, .. } => {
            mcp_body = output.as_function_call_output_payload().body;
            if let FunctionCallOutputBody::Text(text) = mcp_body {
                return text;
            }
            &mcp_body
        }
        _ => return String::new(),
    };
    match body {
        FunctionCallOutputBody::Text(text) => text.clone(),
        FunctionCallOutputBody::ContentItems(items) => items
            .iter()
            .filter_map(|item| match item {
                FunctionCallOutputContentItem::InputText { text } => Some(text.as_str()),
                FunctionCallOutputContentItem::InputImage { .. }
                | FunctionCallOutputContentItem::EncryptedContent { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}
