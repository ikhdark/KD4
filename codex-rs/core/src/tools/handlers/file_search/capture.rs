//! Owns ripgrep's captured output when the search did not finish cleanly.

use serde_json::json;

use crate::tools::context::ToolInvocation;

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CaptureFailure {
    ExactCaptureOverflow,
    CleanupFailed,
    Timeout,
    CollectionFailed,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum CaptureRetention {
    Unavailable,
    Retained,
}

/// Retain exact bytes, including a possible split UTF-8/JSON record, through the
/// existing artifact owner. A complete retained prefix is not a complete search.
pub(super) async fn retain_capture(invocation: &ToolInvocation, stream: &str, bytes: Vec<u8>) -> serde_json::Value {
    let canonical = codex_tools::CanonicalToolResult::bytes(bytes);
    let artifact = crate::tools::command_output_artifact::create_canonical_output_artifact(
        invocation.step_context.turn.config.codex_home.as_path(),
        &invocation.session.thread_id.to_string(),
        &canonical,
    ).await;
    let mut receipt = json!({"stream":stream,"captured_bytes":canonical.exact_bytes,
        "canonical_sha256":canonical.sha256,"capture_complete":false,
        "retention_status":CaptureRetention::Unavailable});
    if let Some(id) = artifact.artifact_id().filter(|_| artifact.complete) {
        match invocation.session.try_register_tool_artifact_origin(
            id.clone(), invocation.call_id.clone(), canonical.exact_bytes, canonical.sha256.clone(),
        ).await {
            Ok(()) => {
                receipt["retention_status"] = json!(CaptureRetention::Retained);
                receipt["artifact_id"] = json!(id);
                receipt["recovery"] = json!({"tool":"read_tool_output","arguments":{
                    "artifact_id":id,"selectors":[{"kind":"bytes","start":0,
                        "end":canonical.exact_bytes.min(4096)}]}});
            }
            Err(error) => receipt["error"] = json!(error.to_string()),
        }
    } else {
        receipt["error"] = json!(artifact.error);
    }
    receipt
}
