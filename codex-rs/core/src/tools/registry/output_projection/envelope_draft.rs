//! Owns the facts every projection envelope of one output starts from.

use codex_tools::CanonicalToolResult;
use codex_tools::ToolProjectionV1;
use serde_json::Value;

use crate::tools::registry::output_projection::ProjectionSelectionFacts;

pub(super) struct EnvelopeDraft<'a> {
    pub(super) selection_facts: &'a ProjectionSelectionFacts,
    pub(super) origin_call_id: &'a str,
    pub(super) preserved_content: &'a [Value],
    pub(super) tool_name: &'a str,
    pub(super) outcome: &'a str,
    pub(super) canonical: &'a CanonicalToolResult,
}

impl EnvelopeDraft<'_> {
    pub(super) fn new_envelope(
        &self,
        essential_inline: &Value,
        projected_text: &str,
        artifact_id: Option<String>,
    ) -> ToolProjectionV1 {
        let Self { selection_facts, origin_call_id, preserved_content, tool_name, outcome, canonical } = self;
        let result_value = serde_json::json!({
            "essential": essential_inline,
            "selection": {
                "mode": selection_facts.mode,
                "origin_call_id": origin_call_id,
                "available_fragments": selection_facts.available_fragments,
                "selected_fragments": selection_facts.selected_fragments,
                "exact_duplicates_removed": selection_facts.exact_duplicates_removed,
                "selected_ids": selection_facts.selected_ids,
                "omitted_inline_ids": selection_facts.omitted_inline_ids,
                "partial_ids": selection_facts.partial_ids,
            },
            "selected_text": projected_text,
            "preserved_content": preserved_content,
            "artifact": null,
        });
        ToolProjectionV1 {
            version: 1,
            tool: tool_name.to_string(),
            outcome: outcome.to_string(),
            canonical_sha256: canonical.sha256.clone(),
            canonical_bytes: canonical.exact_bytes,
            canonical_approximate_tokens: canonical.approximate_tokens,
            canonical_complete: canonical.complete,
            model_bytes: 0,
            model_approximate_tokens: 0,
            artifact_id,
            sections: Vec::new(),
            omitted_sections: Vec::new(),
            result: result_value,
        }
    }
}
