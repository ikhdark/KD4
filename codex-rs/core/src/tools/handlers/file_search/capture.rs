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
    InvalidTextEncoding,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum CaptureRetention {
    Unavailable,
    Retained,
}

/// Retain each nonempty stream or match projection under its own identity.
pub(super) async fn retain_search_streams(
    invocation: &ToolInvocation,
    primary: (&str, Vec<u8>),
    stderr: Vec<u8>,
    complete: bool,
) -> Vec<serde_json::Value> {
    let mut captures = Vec::new();
    for (stream, bytes) in [primary, ("stderr", stderr)] {
        if !bytes.is_empty() {
            captures.push(retain_capture(invocation, stream, bytes, complete).await);
        }
    }
    captures
}

/// A complete retained byte artifact may still represent only a captured prefix.
async fn retain_capture(
    invocation: &ToolInvocation,
    stream: &str,
    bytes: Vec<u8>,
    complete: bool,
) -> serde_json::Value {
    let canonical = codex_tools::CanonicalToolResult::bytes(bytes);
    let artifact = crate::tools::command_output_artifact::create_canonical_output_artifact(
        invocation.step_context.turn.config.codex_home.as_path(),
        &invocation.session.thread_id.to_string(),
        &canonical,
    ).await;
    let mut receipt = json!({"stream":stream,"captured_bytes":canonical.exact_bytes,
        "canonical_sha256":canonical.sha256,"capture_complete":complete,
        "retention_status":CaptureRetention::Unavailable});
    if let Some(id) = artifact.artifact_id().filter(|_| artifact.complete) {
        match invocation.session.try_register_tool_artifact_origin(
            id.clone(), invocation.call_id.clone(), canonical.exact_bytes, canonical.sha256.clone(),
        ).await {
            Ok(()) => {
                receipt["retention_status"] = json!(CaptureRetention::Retained);
                receipt["artifact_id"] = json!(id);
                receipt["recovery"] = crate::tools::command_output_artifact::byte_recovery_recipe(id, canonical.exact_bytes.min(4096));
            }
            Err(error) => receipt["error"] = json!(error.to_string()),
        }
    } else {
        receipt["error"] = json!(artifact.error);
    }
    receipt
}
