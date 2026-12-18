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
use super::rendering::serialize_projection_with_limit;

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
    pub(super) response_non_text_tokens: usize,
    pub(super) response_non_text_bytes: usize,
}

impl ModelToolProjection {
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
        let projected_text = envelope.result["selected_text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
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
            let selected_text = projected_text.as_str();
            let accepted_candidate =
                [selected_text, ""]
                    .into_iter()
                    .find_map(|selected_text| {
                        let candidate_bounded = serialize_projection_with_limit(
                            candidate.clone(),
                            selected_text,
                            self.applied_token_limit.saturating_sub(self.response_non_text_tokens),
                        )?;
                        let accepted_envelope = candidate_bounded.envelope().cloned()?;
                        drained_content_survived(
                            &accepted_envelope,
                            preserved_start,
                            &continuation.preserved_content,
                        )
                        .then_some((candidate_bounded, accepted_envelope))
                    });
            if let Some((candidate_bounded, accepted_envelope)) = accepted_candidate {
                envelope = accepted_envelope;
                bounded = candidate_bounded;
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
