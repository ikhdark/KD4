//! Owns the facts every projection envelope of one output starts from.

use codex_tools::CanonicalToolResult;
use codex_tools::ToolProjectionV1;
use serde_json::Value;

pub(super) struct EnvelopeDraft<'a> {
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
        let Self { preserved_content, tool_name, outcome, canonical } = self;
        let result_value = serde_json::json!({
            "essential": essential_inline,
            "selected_text": projected_text,
            "preserved_content": preserved_content,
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
