//! Owns the evidence a finished wait leaves for turn control.

use codex_protocol::protocol::DeterministicContinuationClass;
use codex_protocol::protocol::DeterministicContinuationHostAction;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use sha2::Digest;
use sha2::Sha256;

use crate::tools::code_mode::ExecContext;
use crate::tools::context::FunctionToolOutput;

pub(super) fn terminal_wait_owner_signal(
    outcome: &codex_code_mode::WaitOutcome,
    cell_id: &codex_code_mode::CellId,
) -> Option<serde_json::Value> {
    let response = match outcome {
        codex_code_mode::WaitOutcome::LiveCell(response) => response,
        // Missing lifecycle evidence reports uncertainty, not a terminal
        // owner state. Retained terminal receipts arrive as LiveCell.
        codex_code_mode::WaitOutcome::MissingCell(_) => return None,
    };
    let state = response.state();
    if !state.is_terminal() {
        return None;
    }
    Some(serde_json::json!({
        "authoritative_wait_owner_v1": {
            "adapter": crate::session::turn_execution::WaitOwnerAdapter::CodeModeCell.as_str(),
            "disposition": crate::session::turn_execution::AuthoritativeWaitDisposition::Terminal.as_str(),
            "owner": cell_id.as_str(),
            "state_revision": state,
        }
    }))
}

fn unchanged_wait_receipt(
    cell_id: &codex_code_mode::CellId,
    suppressed_continuation_count: u32,
) -> TurnTimingDeterministicContinuationReceipt {
    let resource_identity_hash = hex::encode(Sha256::digest(
        format!("code-mode-cell\0{}", cell_id.as_str()).as_bytes(),
    ));
    TurnTimingDeterministicContinuationReceipt {
        class: DeterministicContinuationClass::UnchangedWait,
        wire_identity: String::new(),
        resource_identity_hash,
        // Cell ids are allocated from a never-reused lifecycle namespace by
        // the code-mode owner. Pair that lifecycle identity with its running
        // phase instead of reporting one constant revision for every cell.
        state_revision: hex::encode(Sha256::digest(format!(
            "code-mode-cell-lifecycle\0{}\0running",
            cell_id.as_str()
        ))),
        host_action: DeterministicContinuationHostAction::AwaitStateChange,
        action_bounds_hash: hex::encode(Sha256::digest(
            b"operation-lifetime:cell-terminal-or-turn-cancellation",
        )),
        suppressed_continuation_count,
    }
}

pub(in crate::tools::code_mode) fn attach_drained_wait_evidence(
    exec: &ExecContext,
    mut output: FunctionToolOutput,
    cell_id: &codex_code_mode::CellId,
    drained_observations: u32,
) -> FunctionToolOutput {
    exec.turn
        .turn_timing_state
        .record_internally_drained_waits(drained_observations);
    if drained_observations > 0 {
        output = output.with_deterministic_continuation_receipt(unchanged_wait_receipt(
            cell_id,
            drained_observations,
        ));
    }
    output
}
