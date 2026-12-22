use codex_code_mode_protocol::CellId;
use codex_code_mode_protocol::RuntimeResponse;
use codex_code_mode_protocol::WaitOutcome;
use codex_code_mode_protocol::WaitRequest;
use codex_code_mode_protocol::host::WireCellId;
use codex_code_mode_protocol::host::WireRuntimeResponse;
use codex_code_mode_protocol::host::WireWaitOutcome;
use codex_code_mode_protocol::host::WireWaitRequest;

use super::RemoteSession;

pub(super) fn public_cell_id(generation: u64, cell_id: &WireCellId) -> CellId {
    generation_cell_id(generation, cell_id.as_str())
}

fn generation_cell_id(generation: u64, id: &str) -> CellId {
    if generation == 1 {
        CellId::new(id.to_string())
    } else {
        CellId::new(format!("g{generation}:{id}"))
    }
}

pub(in crate::remote_session::connection) fn remote_cell_id(
    session: &RemoteSession,
    cell_id: &CellId,
) -> Result<WireCellId, String> {
    let id = cell_id.as_str();
    let remote_id = if session.generation == 1 {
        (!(id.starts_with('g') && id.contains(':'))).then_some(id)
    } else {
        id.strip_prefix(&format!("g{}:", session.generation))
    };
    remote_id
        .map(WireCellId::new)
        .ok_or_else(|| format!("cell {cell_id} belongs to a stale code-mode host generation"))
}

pub(super) fn remote_wait_request(
    session: &RemoteSession,
    mut request: WaitRequest,
) -> Result<WireWaitRequest, String> {
    let cell_id = match remote_cell_id(session, &request.cell_id) {
        Ok(id)
            if !request
                .recovery
                .as_ref()
                .is_some_and(|recovery| recovery.terminal_only) =>
        {
            id
        }
        result => {
            let Some(recovery) = request.recovery.as_mut() else {
                return result.map(|_| unreachable!());
            };
            // Only a terminal-receipt lookup may cross the generation fence.
            recovery.terminal_only = true;
            WireCellId::new(request.cell_id.as_str())
        }
    };
    Ok(WireWaitRequest {
        cell_id,
        yield_time_ms: request.yield_time_ms,
        recovery: request.recovery,
    })
}

pub(super) fn public_runtime_response(
    generation: u64,
    mut response: RuntimeResponse,
) -> RuntimeResponse {
    let id = response.cell_id_mut();
    *id = generation_cell_id(generation, id.as_str());
    response
}

pub(super) fn public_wait_outcome(generation: u64, outcome: WaitOutcome) -> WaitOutcome {
    match outcome {
        WaitOutcome::LiveCell(response) => {
            WaitOutcome::LiveCell(public_runtime_response(generation, response))
        }
        WaitOutcome::MissingCell(response) => {
            WaitOutcome::MissingCell(public_runtime_response(generation, response))
        }
    }
}

pub(super) fn runtime_response_cell_id(response: &WireRuntimeResponse) -> &WireCellId {
    match response {
        WireRuntimeResponse::Yielded { cell_id, .. }
        | WireRuntimeResponse::ExplicitYield { cell_id, .. }
        | WireRuntimeResponse::Terminated { cell_id, .. }
        | WireRuntimeResponse::Result { cell_id, .. } => cell_id,
    }
}

pub(super) fn wait_outcome_cell_id(outcome: &WireWaitOutcome) -> &WireCellId {
    match outcome {
        WireWaitOutcome::LiveCell(response) | WireWaitOutcome::MissingCell(response) => {
            runtime_response_cell_id(response)
        }
    }
}
