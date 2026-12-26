//! Owns retaining the bytes of a read as an immutable snapshot.

use std::sync::Arc;

use crate::tools::command_output_artifact::CanonicalOutputArtifact;
use crate::tools::context::ToolInvocation;

const NO_SNAPSHOT_CONTINUATION: &str =
    "No snapshot continuation is available. Use read_file to cover missing selections in smaller requests on the same authorized source; check source identity before combining results.";

// New snapshots share backing by byte identity. An attached artifact takes
// the separate re-registration path below, not a second creation transaction.
pub(super) async fn create_backed_snapshot(
    invocation: &ToolInvocation,
    canonical: &Arc<codex_tools::CanonicalToolResult>,
) -> CanonicalOutputArtifact {
    let backing = invocation.session
        .source_snapshot_backing(canonical.exact_bytes, &canonical.sha256)
        .await;
    invocation.session
        .create_source_snapshot_artifact(invocation.call_id.clone(), Arc::clone(canonical), backing)
        .await
}

pub(super) fn snapshot_failure(artifact: &CanonicalOutputArtifact) -> String {
    artifact.error.clone().unwrap_or_else(|| "unable to retain the complete file snapshot".into())
}

// Both initial selection and envelope refitting can emit recovery instructions.
// Drop unusable cursors, not independent selector errors or missing-key hints.
pub(super) fn without_snapshot(result: &mut codex_tool_artifacts::ReadToolOutputResult) {
    use codex_tool_artifacts::ToolOutputSelectorStatus as Status;

    result.retained_bytes = 0;
    for row in &mut result.results {
        let had_cursor = row.continuation.take().is_some();
        row.child_selectors.clear();
        row.subdivision_plan = None;
        let needs_snapshot = match row.status {
            Status::Invalid | Status::NotFound => false,
            Status::SelectorTooLarge => !row.selector.is_paged(),
            Status::AggregateOmitted => true,
            Status::Ok => had_cursor || (row.selector.is_search()
                && row.value.as_ref().is_some_and(|v| v.get("missing_context").is_some())),
        };
        if needs_snapshot {
            row.message = Some(NO_SNAPSHOT_CONTINUATION.into());
        }
    }
}

/// The immutable snapshot later selections of one read recover from, if any.
#[derive(Default)]
pub(super) struct RetainedSnapshot {
    pub(super) artifact: Option<CanonicalOutputArtifact>,
    /// Present only when the complete snapshot is recoverable.
    pub(super) artifact_id: Option<String>,
    pub(super) error: Option<String>,
}

pub(super) async fn retain_snapshot(
    invocation: &ToolInvocation,
    canonical: &Arc<codex_tools::CanonicalToolResult>,
) -> RetainedSnapshot {
    let mut artifact_created = false;
    let reused = if let Some(id) = invocation
        .session
        .reusable_tool_artifact(
            &invocation.call_id,
            canonical.exact_bytes,
            &canonical.sha256,
        )
        .await
    {
        let artifact =
            codex_tool_artifacts::attach_canonical_output_artifact(
                &invocation.step_context.turn.config.codex_home,
                &invocation.session.thread_id.to_string(),
                &id,
                canonical,
            )
            .await;
        artifact.complete.then_some(artifact)
    } else {
        None
    };
    let artifact = Some(match reused {
        Some(artifact) => artifact,
        None => {
            artifact_created = true;
            create_backed_snapshot(invocation, canonical).await
        }
    });
    let mut artifact_id = artifact
        .as_ref()
        .filter(|artifact| artifact.complete)
        .and_then(CanonicalOutputArtifact::artifact_id);
    let registration_error = if !artifact_created && let Some(id) = &artifact_id {
        invocation
            .session
            .try_register_tool_artifact_origin(
                id.clone(),
                invocation.call_id.clone(),
                canonical.exact_bytes,
                canonical.sha256.clone(),
            )
            .await.err().map(|error| error.to_string())
    } else {
        None
    };
    if registration_error.is_some() {
        artifact_id = None;
    }
    let error = registration_error.or_else(||
        artifact
            .as_ref()
            .filter(|_| artifact_id.is_none())
            .map(snapshot_failure));
    RetainedSnapshot { artifact, artifact_id, error }
}
