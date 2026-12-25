//! Owns letting the user choose between two verified artifacts.

use codex_protocol::tool_failure::ToolFailureCode;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::checksum_file::FileChecksum;
use crate::tools::handlers::checksum_file::checksum_source;
use super::user_input_not_started;

pub(super) const ARTIFACT_PICKER_TIMEOUT_MS: u64 = 5 * 60 * 1_000;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ArtifactBinding {
    pub(super) path: String,
    pub(super) sha256: String,
}

pub(super) type ArtifactBindings = [ArtifactBinding; 2];

pub(super) fn handoff_error(message: &str) -> FunctionCallError {
    user_input_not_started(
        ToolFailureCode::InvalidInput,
        format!("No artifact selected: {message}"),
        "artifact_handoff_rejected",
    )
}

pub(super) async fn observe_artifacts(
    invocation: &ToolInvocation,
    artifacts: &ArtifactBindings,
) -> Option<[FileChecksum; 2]> {
    async fn observe(invocation: &ToolInvocation, artifact: &ArtifactBinding) -> Option<FileChecksum> {
        let current = checksum_source(invocation, &artifact.path).await.ok()?;
        current.sha256.eq_ignore_ascii_case(&artifact.sha256).then_some(current)
    }
    // Use the same cancellable, sandboxed owner as the ordinary checksum tool.
    let (first, second) = tokio::join!(
        observe(invocation, &artifacts[0]),
        observe(invocation, &artifacts[1]),
    );
    Some([first?, second?])
}

pub(super) fn same_artifacts(offered: &[FileChecksum; 2], verified: &[FileChecksum; 2]) -> bool {
    offered.iter().zip(verified).all(|(offered, verified)| {
        offered.source_identity == verified.source_identity
            && offered.environment_id == verified.environment_id
            && offered.path == verified.path
            && offered.sha256 == verified.sha256
            && offered.bytes_hashed == verified.bytes_hashed
    })
}
