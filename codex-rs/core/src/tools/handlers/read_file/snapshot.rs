//! Owns retaining the bytes of a read as an immutable snapshot.

use std::sync::Arc;

use crate::tools::command_output_artifact::CanonicalOutputArtifact;
use crate::tools::context::ToolInvocation;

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
            row.message = Some("No snapshot continuation is available; use read_file with smaller selections.".into());
        }
    }
}
