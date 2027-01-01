//! Core authorization and exact-delivery adapter for revision-bound range reads.
use codex_file_system::{ExecutorFileSystem, FILE_RANGE_MAX_BYTES};
use codex_tools::JsonToolOutput;
use codex_utils_path_uri::PathUri;
use codex_tool_artifacts::source::ranges::{LineScan, RangeReadOptions};
pub(super) use codex_tool_artifacts::source::ranges::binary_recovery;
use super::ReadFileArgs;
use crate::FunctionCallError;
use crate::tools::context::{ToolCallSource, ToolInvocation};

pub(super) async fn read_ranges(
    invocation: &ToolInvocation,
    args: &ReadFileArgs,
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
) -> Result<JsonToolOutput, FunctionCallError> {
    let script = matches!(invocation.source, ToolCallSource::CodeMode { .. });
    // Leave room for worst-case JSON escaping and metadata on direct delivery.
    // Script pages stay well below the existing 1 MiB serialized payload cap.
    let remaining = if script {
        FILE_RANGE_MAX_BYTES
    } else {
        let policy: codex_protocol::protocol::TruncationPolicy = invocation
            .step_context
            .turn
            .model_info
            .truncation_policy
            .into();
        invocation.step_context.model_output_token_limit(
            &invocation.session, policy.token_budget(),
        ).await
            .saturating_sub(2_000)
            .saturating_mul(4)
            .saturating_div(6)
            .clamp(1, 8_192)
    };

    let fits = |value: &serde_json::Value| super::projection::file_projection_fits(value, invocation);
    let mut scan = invocation.step_context.turn.agent_task_binding.get()
        .and_then(Option::as_ref).map(|_| LineScan::default());
    let output = codex_tool_artifacts::source::ranges::read_ranges(
        RangeReadOptions {
            selectors: args.selectors.as_deref(),
            if_source_hash: args.if_source_hash.as_deref(),
            if_file_revision: args.if_file_revision.as_deref(),
            encoding: args.encoding,
            max_bytes: remaining,
            line_scan: scan.as_mut(),
            delivery_fits: (!script).then_some(&fits as &(dyn Fn(&serde_json::Value) -> bool + Sync)),
        },
        &invocation.cancellation_token,
        fs, path,
    ).await?;
    let mut result = deliver(invocation, output).await?;
    if let Some(scan) = scan
        && result.value()["file_bytes"].as_u64().is_some_and(|size| size > super::MAX_FILE_BYTES as u64)
        && let Some(read) = scan.delivered(result.value())
    {
        result = result.with_sampling_request_signal(serde_json::json!({"live_line_read": read}));
    }
    Ok(result)
}

pub(super) async fn deliver(
    invocation: &ToolInvocation,
    output: serde_json::Value,
) -> Result<JsonToolOutput, FunctionCallError> {
    let valid_rows = output["results"].as_array().is_some_and(|rows| !rows.is_empty() &&
        rows.iter().all(|row| codex_tool_artifacts::ToolOutputSelectorResult::row_status(row)
            == Some(codex_tool_artifacts::ToolOutputSelectorStatus::Ok)));
    let success = valid_rows && codex_verification::read::delivered(&output);
    if success
        && let Some(uri) = output["canonical_uri"].as_str()
        && let Ok(path) = PathUri::parse(uri)
    {
        invocation.session.services.agents_md_manager.note_read(
            &invocation.step_context.turn.config, &invocation.step_context.environments,
            &path.inferred_native_path_string(),
        );
    }
    let result = JsonToolOutput::with_success(output.clone(), Some(success))
        .with_code_mode_failure_as_data()
        .with_model_value(output.clone());
    crate::tools::context::ensure_exact_model_delivery(&result, invocation)?;
    Ok(result)
}
