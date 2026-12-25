//! Owns the receipt of a command the sandbox refused.

use std::time::Duration;

use codex_utils_output_truncation::approx_token_count;

use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::command_output_artifact::replace_raw_output_artifact;
use crate::tools::context::ExecCommandToolOutput;
use crate::tools::context::ToolOutput;
use crate::tools::context::boxed_tool_output;
use crate::unified_exec::UnifiedExecContext;
use crate::unified_exec::generate_chunk_id;

use super::diagnostics::attach_command_failure_advisory;
use super::launch_result::LaunchedCommand;

pub(super) async fn sandbox_denial_receipt(
    launched: LaunchedCommand<'_>,
    output_text: String,
    exit_code: i32,
    duration: Duration,
    finalized_artifact: RawOutputArtifact,
) -> Box<dyn ToolOutput> {
    let UnifiedExecContext { session, turn, call_id, .. } = launched.context;
    let original_token_count = approx_token_count(&output_text);
    let mut response = ExecCommandToolOutput {
        search_scope: None,
        stream_chunks: None,
        stream_ranges: None,
        environment_receipt: codex_utils_pty::process_observation::ProcessObservationContext::current()
            .map(|context| context.snapshot()),
        collector_complete: None,
        output_ranges: Some(crate::unified_exec::head_tail_buffer::OutputChunkRanges {
            range: 0..output_text.len() as u64,
            gap: None,
        }),
        process_output: None,
        sandbox_denied: true,
        error: None,
        validation: launched.validation,
        event_call_id: call_id.clone(),
        chunk_id: generate_chunk_id(),
        wall_time: duration,
        raw_output: output_text.into_bytes(),
        truncation_policy: turn.model_info.truncation_policy.into(),
        max_output_tokens: launched.max_output_tokens,
        // Sandbox denial is terminal, so there is no live
        quiet_on_success: false,
        // process for write_stdin to resume.
        process_id: None,
        session_capabilities: None,
        exit_code: Some(exit_code),
        process_exited: true,
        search_no_match: false,
        original_token_count: Some(original_token_count),
        hook_command: Some(launched.hook_command),
        tool_cwd: Some(launched.site.cwd.clone()),
        raw_output_artifact: Some(finalized_artifact),
        repair_notice: launched.repair_notice,
        validation_receipt_id: None,
        criterion_evidence: None,
        pending_deferred_completions: Vec::new(),
    };
    attach_command_failure_advisory(&mut response, &launched.command_invocation);
    response
        .prepare_recovery_artifact(
            turn.config.codex_home.as_path(),
            &session.thread_id.to_string(),
        )
        .await;
    boxed_tool_output(response)
}

pub(super) async fn finalize_sandbox_denial_artifact(
    pending_artifact: &RawOutputArtifact,
    preserved_artifact: Option<RawOutputArtifact>,
    fallback_output: &[u8],
) -> RawOutputArtifact {
    match preserved_artifact {
        Some(artifact) => artifact,
        None => replace_raw_output_artifact(pending_artifact, fallback_output).await,
    }
}
