use codex_tool_artifacts::SelectionStatus;
use codex_tool_artifacts::source::ReadMode;
use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::command_output_artifact::ToolOutputSelector;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use codex_tool_artifacts::source::encoding;
use codex_tool_artifacts::source::structure::FileSelector;

use super::acquisition::EnvironmentFileRead;
use super::MAX_FILE_BYTES;
use super::ReadFileArgs;
use super::projection::file_projection_fits;
use super::ranges;

const CONFINED_CONTENT_WITHHELD: &str =
    "Content was withheld before display. No snapshot was retained. Confined reads do not support live byte recovery; do not reopen without confinement.";
const UNSUPPORTED_CONTENT_WITHHELD: &str =
    "Content was withheld before display. Classification covers only inspected_bytes (see classification_scope), not definitive format detection. No snapshot was retained. If an original-byte preview is needed, pass one binary_recovery entry's arguments to read_file; this reads current bytes under the same permissions and bounds.";
const BINARY_BYTES_WITHHELD: &str =
    "Binary bytes withheld. Use read_tool_output with this artifact_id and a bytes selector to recover the immutable original.";

/// The decoder consumes its input and drops large rejected buffers. Keep a
/// temporary copy only for plausible control-byte refusals with literal work;
/// the decoder's actual verdict still gates the scan. No recovery read.
pub(super) struct WithheldSearch {
    bytes: Vec<u8>,
    terms: Vec<(usize, String, usize, usize)>,
}

impl WithheldSearch {
    pub(super) fn prepare(args: &ReadFileArgs, bytes: Vec<u8>) -> Option<Self> {
        use codex_tool_artifacts::ARTIFACT_SEARCH_MAX_QUERY_BYTES;
        use codex_tool_artifacts::ARTIFACT_SEARCH_MAX_RESULTS;

        let selectors = args.selectors.as_ref()?;
        if args.revision.is_some() || args.encoding.is_some() || args.if_source_hash.is_some()
            || args.if_file_revision.is_some() || bytes.len() > MAX_FILE_BYTES
        {
            return None;
        }
        // Don't add a content fingerprint or search oracle on common secret paths.
        if args.path.split(['/', '\\']).any(|part| {
            let name = part.trim_end_matches(['.', ' ']).to_ascii_lowercase();
            matches!(name.as_str(), ".ssh" | ".aws" | ".gnupg" | ".env" | ".netrc" | "_netrc"
                | ".npmrc" | ".pypirc" | "auth.json" | "credentials" | "credentials.json"
                | "id_rsa" | "id_ed25519" | "id_ecdsa")
                || name.starts_with(".env.") || name.contains("secret")
                || name.ends_with(".key") || name.ends_with(".pem")
        }) {
            return None;
        }
        let mut budget = 256 * 1024 * 1024usize;
        let mut terms = Vec::new();
        for (index, selector) in selectors.iter().enumerate() {
            let FileSelector::Exact(ToolOutputSelector::Search {
                query, regex: false, case_insensitive: false, enclosing: false,
                exact_match_count: true, start_byte, max_results, ..
            }) = selector else {
                continue;
            };
            if query.is_empty() || query.len() > ARTIFACT_SEARCH_MAX_QUERY_BYTES
                || *max_results == 0 || *start_byte > bytes.len() as u64
            {
                continue;
            }
            if bytes.len() > budget {
                break;
            }
            budget -= bytes.len();
            terms.push((
                index,
                query.clone(),
                *start_byte as usize,
                (*max_results).min(ARTIFACT_SEARCH_MAX_RESULTS),
            ));
        }
        // The decoder already classified the file. The output handler
        // requires UTF-8; keep NUL-containing files out of the search.
        if terms.is_empty() || memchr::memchr(0, &bytes).is_some() {
            return None;
        }
        Some(Self { bytes, terms })
    }

    async fn positions(self, invocation: &ToolInvocation) -> Option<serde_json::Value> {
        let cancellation = invocation.cancellation_token.clone();
        tokio::task::spawn_blocking(move || {
            let mut searches = Vec::new();
            for (selector_index, query, start_byte, cap) in self.terms {
                if cancellation.is_cancelled() {
                    return None;
                }
                let mut offsets = Vec::with_capacity(cap);
                let mut occurrences = 0usize;
                for offset in memchr::memmem::find_iter(&self.bytes[start_byte..], query.as_bytes()) {
                    occurrences += 1;
                    if occurrences.is_multiple_of(4096) && cancellation.is_cancelled() {
                        return None;
                    }
                    if offsets.len() < cap {
                        let start = start_byte + offset;
                        offsets.push([start, start + query.len()]);
                    }
                }
                searches.push(json!({
                    "selector_index": selector_index, "start_byte": start_byte,
                    "occurrences": occurrences, "offsets": offsets, "omitted": occurrences - offsets.len(),
                }));
            }
            Some(json!({
                "original_sha256": crate::tool_history::sha256(&self.bytes),
                "unit": "original_byte", "context_included": false, "searches": searches,
            }))
        }).await.ok().flatten()
    }
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ClassificationScope {
    CompleteFile,
    Prefix,
}

pub(super) async fn unsupported_text_output(
    invocation: &ToolInvocation,
    args: &ReadFileArgs,
    path: &codex_utils_path_uri::PathUri,
    environment_id: &str,
    (file_bytes, inspected_bytes, revision): (u64, usize, Option<&str>),
    classification: encoding::Classification,
    (snapshot, search): (Option<Vec<u8>>, Option<WithheldSearch>),
) -> Result<EnvironmentFileRead, FunctionCallError> {
    let scope = if inspected_bytes as u64 == file_bytes {
        ClassificationScope::CompleteFile
    } else {
        ClassificationScope::Prefix
    };
    let mut output = json!({
        "path":path.inferred_native_path_string(), "canonical_uri":path.to_string(),
        "environment_id":environment_id, "read_mode":ReadMode::UnsupportedText,
        "file_bytes":file_bytes, "classification":classification,
        "classification_scope":scope,
        "inspected_bytes":inspected_bytes,
        "complete":false, "delivered_selection_complete":false, "selection_status":SelectionStatus::Failed,
        "file_complete":false, "retained_bytes":0, "retained_artifact_complete":false, "results":[],
    });
    if args.confined() {
        output["intent"] = json!(super::arguments::ReadIntent::Confined);
        output["delivery_note"] = json!(CONFINED_CONTENT_WITHHELD);
    } else {
        output["binary_recovery"] = ranges::binary_recovery(path, 0, file_bytes, revision);
        output["delivery_note"] = json!(UNSUPPORTED_CONTENT_WITHHELD);
    }
    if let Some(revision) = revision {
        output["file_revision"] = json!(revision);
    }
    if let Some(search) = search
        && snapshot.is_none()
        && matches!(scope, ClassificationScope::CompleteFile)
        && classification.is_likely_binary_utf8()
        && let Some(positions) = search.positions(invocation).await
    {
        // Fit only the optional spans. Keep exact counts (including misses)
        // and all recovery recipes even when dense hits exceed a direct budget.
        output["literal_positions"] = positions;
        if !matches!(invocation.source, ToolCallSource::CodeMode { .. }) {
            while !file_projection_fits(&output, invocation) {
                let mut shortened = false;
                for entry in output["literal_positions"]["searches"].as_array_mut().into_iter().flatten() {
                    if let Some(spans) = entry["offsets"].as_array_mut().filter(|v| !v.is_empty()) {
                        let removed = spans.len().div_ceil(2);
                        spans.truncate(spans.len() - removed);
                        entry["omitted"] = json!(entry["omitted"].as_u64().unwrap_or_default() + removed as u64);
                        shortened = true;
                    }
                }
                if !shortened {
                    if let Some(fields) = output.as_object_mut() {
                        fields.remove("literal_positions");
                    }
                    break;
                }
            }
        }
    }
    if let Some(bytes) = snapshot
        && !invocation.cancellation_token.is_cancelled()
    {
        let canonical = std::sync::Arc::new(codex_tools::CanonicalToolResult::bytes(bytes));
        let artifact = super::snapshot::create_backed_snapshot(invocation, &canonical).await;
        if artifact.complete && let Some(id) = artifact.artifact_id() {
            output["artifact_id"] = json!(id);
            output["source_sha256"] = json!(canonical.sha256);
            output["canonical_bytes"] = json!(canonical.exact_bytes);
            output["retained_bytes"] = json!(canonical.exact_bytes);
            output["retained_artifact_complete"] = json!(true);
            output["delivery_note"] = json!(BINARY_BYTES_WITHHELD);
        } else {
            output["snapshot_error"] = json!(super::snapshot::snapshot_failure(&artifact));
        }
    }
    let model = if output["retained_artifact_complete"] == true {
        codex_code_mode::model_visible_tool_result(&ToolName::plain("read_file"), &output)
            .unwrap_or_else(|| output.clone())
    } else {
        output.clone()
    };
    let result = JsonToolOutput::with_success(output, Some(false))
        .with_code_mode_failure_as_data()
        .with_model_value(model);
    crate::tools::context::ensure_exact_model_delivery(&result, invocation)?;
    Ok(EnvironmentFileRead::Ranges(result))
}
