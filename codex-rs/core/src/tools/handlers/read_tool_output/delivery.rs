//! Fit retained selections to the delivery budget and project evidence and continuation receipts.
use super::DrainedRecoveryTransaction;
use super::spec::READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES;
use super::spec::READ_TOOL_OUTPUT_TOOL_NAME;
use crate::tools::command_output_artifact::ReadToolOutputError;
use crate::tools::command_output_artifact::ToolOutputSelector;
use crate::tools::command_output_artifact::ToolOutputSnapshot;
use codex_tools::ToolName;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use codex_tool_artifacts::recovery::{drain_recovery_snapshot_with_byte_limit, recovery_envelope};

const MAX_AUTOMATIC_CONTINUATION_PAGES: u32 = 64;

// Fit and deliver exactly the same snapshot envelope. Authenticity and the
// verified descendant owner are part of the direct delivery budget, too.
pub(super) fn snapshot_envelope(
    snapshot: &ToolOutputSnapshot,
    transaction: &DrainedRecoveryTransaction,
    source_thread_id: Option<codex_protocol::ThreadId>,
) -> serde_json::Result<Value> {
    let mut envelope = recovery_envelope(&transaction.output, transaction.continuation_stop.as_ref())?;
    envelope["historical_authenticity"] = serde_json::json!(snapshot.authenticity());
    if let Some(source_thread_id) = source_thread_id {
        envelope["source_thread_id"] = serde_json::json!(source_thread_id);
    }
    Ok(envelope)
}

/// As many of the selectors, in order, as fit together. The others stay in the page's
/// `remaining_selectors`.
pub(super) async fn drain_recovery_snapshot_for_delivery(
    snapshot: &std::sync::Arc<ToolOutputSnapshot>,
    mut selectors: Vec<ToolOutputSelector>,
    token_ceiling: usize,
    max_bytes: usize,
    cancellation_token: &CancellationToken,
    policy: Option<codex_protocol::protocol::TruncationPolicy>,
    source_thread_id: Option<codex_protocol::ThreadId>,
) -> Result<DrainedRecoveryTransaction, ReadToolOutputError> {
    let mut left_out = Vec::new();
    loop {
        let drained = drain_fitting(
            snapshot, selectors.clone(), token_ceiling, max_bytes, cancellation_token, policy, source_thread_id,
        ).await;
        match drained {
            Err(ReadToolOutputError::SelectorsOverBudget) if selectors.len() > 1 && !cancellation_token.is_cancelled() => {
                let mut rest = selectors.split_off(selectors.len() / 2);
                rest.append(&mut left_out);
                left_out = rest;
            }
            Ok(mut transaction) if !left_out.is_empty() => {
                transaction.leave_out(left_out);
                return Ok(transaction);
            }
            drained => return drained,
        }
    }
}

async fn drain_fitting(
    snapshot: &std::sync::Arc<ToolOutputSnapshot>,
    selectors: Vec<ToolOutputSelector>,
    mut token_ceiling: usize,
    max_bytes: usize,
    cancellation_token: &CancellationToken,
    policy: Option<codex_protocol::protocol::TruncationPolicy>,
    source_thread_id: Option<codex_protocol::ThreadId>,
) -> Result<DrainedRecoveryTransaction, ReadToolOutputError> {
    loop {
        let result = drain_recovery_snapshot_with_byte_limit(
            snapshot,
            selectors.clone(),
            token_ceiling,
            max_bytes,
            cancellation_token,
            READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES,
            MAX_AUTOMATIC_CONTINUATION_PAGES,
        )
        .await?;
        let Some(policy) = policy else {
            return Ok(result);
        };
        let envelope = snapshot_envelope(snapshot, &result, source_thread_id)
            .map_err(|error| ReadToolOutputError::Io(error.to_string()))?;
        let projected = codex_code_mode::model_visible_tool_result(
            &ToolName::plain(READ_TOOL_OUTPUT_TOOL_NAME),
            &envelope,
        )
        .unwrap_or(envelope);
        let bytes = codex_protocol::artifact::script_pages::serialized_len(&projected)
            .map_err(|error| ReadToolOutputError::Io(error.to_string()))?;
        // Check the final escaped model view in bytes. Byte policies must not
        // round up to tokens, and the drain's retry margin is inside this cap.
        if bytes <= policy.byte_budget() {
            return Ok(result);
        }
        let margin = crate::tools::command_output_artifact::RECOVERY_RETRY_AVOIDANCE_TOKEN_MARGIN;
        let smaller = token_ceiling
            .saturating_add(margin)
            .saturating_mul(policy.byte_budget())
            / bytes.max(1);
        let smaller = smaller
            .saturating_sub(margin)
            .min(token_ceiling - token_ceiling.div_ceil(4));
        if smaller == 0 || cancellation_token.is_cancelled() {
            return Err(ReadToolOutputError::SelectorsOverBudget);
        }
        token_ceiling = smaller;
    }
}
