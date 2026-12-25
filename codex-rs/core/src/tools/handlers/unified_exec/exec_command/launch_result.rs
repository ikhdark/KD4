//! Owns turning the process owner's launch result into the exec_command receipt.

use crate::tools::command_output_artifact::replace_raw_output_artifact;

pub(super) async fn record_nested_failure_cleanup_state(
    session: &crate::session::Session,
    process_id: u32,
    background_process_expected: bool,
    bound: tokio::time::Instant,
) {
    if let Ok(running) = super::super::bounded_failure_read(
        Some(bound),
        session.services.command_execution.running_process(process_id),
    )
    .await
    {
        crate::tools::tool_dispatch_trace::record_exec_cleanup_state(
            background_process_expected,
            running.is_some(),
        );
    }
}

pub(in crate::tools::handlers::unified_exec) async fn finalize_sandbox_denial_artifact(
    pending_artifact: &crate::tools::command_output_artifact::RawOutputArtifact,
    preserved_artifact: Option<crate::tools::command_output_artifact::RawOutputArtifact>,
    fallback_output: &[u8],
) -> crate::tools::command_output_artifact::RawOutputArtifact {
    match preserved_artifact {
        Some(artifact) => artifact,
        None => replace_raw_output_artifact(pending_artifact, fallback_output).await,
    }
}
