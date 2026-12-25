//! Describes how each request's logical context changed.

use codex_protocol::protocol::TurnTimingModelRequest;
use codex_protocol::protocol::TurnTimingRequestDiagnosticsStatus;
use serde_json::Value;
use serde_json::json;

use super::digest;
use super::super::Capture;
use super::super::REQUEST_ANNOTATION_FIELDS;

impl Capture {
    pub(super) fn request_context_rows(&self, requests: &[TurnTimingModelRequest]) -> Vec<Value> {
        let mut annotations = Vec::new();
        let direct_context = requests.iter().any(|request| request.logical_context_sha256.is_some());
        let mut previous: Option<(&TurnTimingModelRequest, String)> = None;
        for request in requests {
                    let Some(id) = &request.sampling_request_id else { continue; };
                    let mut row = json!({"samplingRequestId":id});
                    if let Some(annotation) = self.annotations.get(id) {
                        for &field in REQUEST_ANNOTATION_FIELDS {
                            if let Some(value) = annotation.get(field) {
                                row[field] = value.clone();
                            }
                        }
                    }
                    // These are full logical-prompt provenance hashes, never WS delta
                    // hashes or token-volume guesses. Ordinary history growth counts.
                    let context = if direct_context { request.logical_context_sha256.clone() } else {
                        request.request_token_categories.as_ref()
                        .filter(|_| request.request_diagnostics_status == TurnTimingRequestDiagnosticsStatus::Complete)
                        .filter(|categories| !categories.prompt_section_sha256.is_empty())
                        .and_then(|categories| digest(&categories.prompt_section_sha256))
                    };
                    if let Some(context) = context {
                        row["contextSha256"] = json!(context);
                        row["contextBasis"] = json!(if direct_context { super::super::LOGICAL_CONTEXT_BASIS }
                            else { "full_logical_prompt_section_hashes_v1" });
                        if let Some((prior, before)) = &previous {
                            if prior.completed_ms.zip(request.dispatch_ms).is_some_and(|(end, start)| end <= start) {
                                row["contextChange"] = if before == &context { Value::Null } else { json!({
        "previousRequestId":prior.sampling_request_id, "beforeSha256":before,
        "afterSha256":context, "reason":"logical_prompt_components_changed",
        "evidenceRef":if direct_context { format!("native:logical_context_sha256:{id}") }
            else { format!("native:prompt_section_sha256:{id}") }
                                }) };
                            }
                        } else if annotations.is_empty() {
                            row["contextChange"] = Value::Null;
                        }
                        previous = Some((request, context));
                    } else {
                        previous = None;
                    }
                    annotations.push(row);
                }
        annotations
    }
}
