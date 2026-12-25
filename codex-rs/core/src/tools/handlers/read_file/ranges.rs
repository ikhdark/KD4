//! Core authorization and exact-delivery adapter for revision-bound range reads.
use codex_file_system::{ExecutorFileSystem, FILE_RANGE_MAX_BYTES};
use codex_tools::JsonToolOutput;
use codex_utils_path_uri::PathUri;
use codex_tool_artifacts::source::ranges::RangeReadOptions;
pub(super) use codex_tool_artifacts::source::ranges::binary_recovery;
use super::ReadFileArgs;
use crate::FunctionCallError;
use crate::tools::context::{ToolCallSource, ToolInvocation};

pub(super) async fn read_ranges(
    invocation: &ToolInvocation,
    args: &ReadFileArgs,
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    environment_id: &str,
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
    let output = codex_tool_artifacts::source::ranges::read_ranges(
        RangeReadOptions {
            selectors: args.selectors.as_deref(),
            if_source_hash: args.if_source_hash.as_deref(),
            if_file_revision: args.if_file_revision.as_deref(),
            encoding: args.encoding,
            max_bytes: remaining,
            delivery_fits: (!script).then_some(&fits as &(dyn Fn(&serde_json::Value) -> bool + Sync)),
        },
        &invocation.cancellation_token,
        fs, path, environment_id,
    ).await?;
    deliver(invocation, args, environment_id, output).await
}

pub(super) async fn deliver(
    invocation: &ToolInvocation,
    args: &ReadFileArgs,
    environment_id: &str,
    output: serde_json::Value,
) -> Result<JsonToolOutput, FunctionCallError> {
    let primary = invocation.step_context.environments.primary()
        .is_some_and(|env|env.environment_id == environment_id);
    let valid_rows = output["results"].as_array().is_some_and(|rows| !rows.is_empty() &&
        rows.iter().all(|row| codex_tool_artifacts::ToolOutputSelectorResult::row_status(row)
            == Some(codex_tool_artifacts::ToolOutputSelectorStatus::Ok)));
    let coverage = codex_verification::read::coverage(&output, valid_rows, primary);
    let success = coverage.delivered();
    if success
        && let Some(uri) = output["canonical_uri"].as_str()
        && let Ok(path) = PathUri::parse(uri)
    {
        invocation.session.services.agents_md_manager.note_read(
            &invocation.step_context.turn.config, &invocation.step_context.environments,
            environment_id, &path.inferred_native_path_string(),
        );
    }
    let result = JsonToolOutput::with_success(output.clone(), Some(success))
        .with_code_mode_failure_as_data()
        .with_model_value(output.clone());
    crate::tools::context::ensure_exact_model_delivery(&result, invocation)?;
    if let Some(uri) = result.value()["canonical_uri"].as_str()
        && !result.value()["unchanged"].as_bool().unwrap_or(false)
    {
        crate::session::turn_execution::record_complete_obligation_read(
            invocation,
            &args.path,
            uri,
            environment_id,
            coverage.readback(),
        ).await;
    }
    Ok(result)
}
