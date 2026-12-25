//! Owns letting the user choose between two verified artifacts.

use codex_protocol::tool_failure::ToolFailureCode;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::checksum_file::FileChecksum;
use crate::tools::handlers::checksum_file::checksum_source;
use super::user_input_not_started;
use codex_protocol::request_user_input::RequestUserInputQuestion;
use super::artifact_handoff;

pub(super) const ARTIFACT_PICKER_TIMEOUT_MS: u64 = 5 * 60 * 1_000;

fn artifact_choice_description(
    path: impl std::fmt::Display,
    sha256: impl std::fmt::Display,
) -> String {
    format!(
        "Return the verified path and checksum without running anything: {path} (SHA-256 {sha256})."
    )
}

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

pub(super) async fn offer_artifacts(
    invocation: &ToolInvocation,
    args: &mut codex_protocol::request_user_input::RequestUserInputArgs,
    handoff: &Option<[artifact_handoff::ArtifactBinding; 2]>,
) -> Result<
    Option<(
        RequestUserInputQuestion,
        [super::super::checksum_file::FileChecksum; 2],
    )>,
    FunctionCallError,
> {
    let offered = if let Some(artifacts) = handoff.as_ref() {
        let [question] = args.questions.as_mut_slice() else {
            return Err(handoff_error("artifact handoff requires one question"));
        };
        let Some([first, second]) = question.options.as_deref_mut() else {
            return Err(handoff_error("artifact handoff requires two displayed options"));
        };
        let first_label = first.label.trim();
        let second_label = second.label.trim();
        if question.is_secret
            || first_label.is_empty()
            || second_label.is_empty()
            || first_label == second_label
        {
            return Err(handoff_error(
                "artifact handoff requires distinct, nonblank, non-secret choices",
            ));
        }
        let observed = observe_artifacts(invocation, artifacts)
            .await
            .ok_or_else(|| handoff_error("the two artifact paths and verified hashes do not match"))?;
        if observed[0].source_identity == observed[1].source_identity {
            return Err(handoff_error("artifact handoff requires distinct artifacts"));
        }
        // Show the actual target and effect that the host will dispatch,
        // not an artifact identity asserted only in model-written prose.
        for (option, artifact) in [first, second].into_iter().zip(&observed) {
            option.description = artifact_choice_description(&artifact.path, &artifact.sha256);
        }
        Some((question.clone(), observed))
    } else {
        None
    };
    Ok(offered)
}
