//! Owns the mapping between protocol types and session-runtime types.

use codex_code_mode_protocol::CellId;
use codex_code_mode_protocol::DEFAULT_TOOL_TIMEOUT_MS;
use codex_code_mode_protocol::ExecuteRequest;
use codex_code_mode_protocol::FunctionCallOutputContentItem;
use codex_code_mode_protocol::ImageDetail;
use codex_code_mode_protocol::MAX_TOOL_TIMEOUT_MS;
use codex_code_mode_protocol::RuntimeResponse;
use codex_code_mode_protocol::WaitOutcome;

use crate::session_runtime as runtime;

pub(super) fn runtime_request(request: ExecuteRequest) -> runtime::CreateCellRequest {
    let default_tool_timeout_ms = request
        .default_tool_timeout_ms
        .unwrap_or(DEFAULT_TOOL_TIMEOUT_MS)
        .min(MAX_TOOL_TIMEOUT_MS);
    runtime::CreateCellRequest {
        state_path: request.state_path,
        worker_scratch: request.worker_scratch,
        tool_call_id: request.tool_call_id,
        enabled_tools: request.enabled_tools,
        source: request.source,
        default_tool_timeout_ms,
    }
}

pub(super) fn runtime_cell_id(cell_id: &CellId) -> runtime::CellId {
    runtime::CellId::new(cell_id.as_str())
}

pub(super) fn protocol_cell_id(cell_id: &runtime::CellId) -> CellId {
    CellId::new(cell_id.as_str().to_string())
}

pub(super) fn runtime_response(
    cell_id: &CellId,
    event: runtime::CellEvent,
) -> Result<RuntimeResponse, String> {
    match event {
        runtime::CellEvent::Yielded { content_items } => Ok(RuntimeResponse::Yielded {
            cell_id: cell_id.clone(),
            content_items: content_items.into_iter().map(output_item).collect(),
        }),
        runtime::CellEvent::ExplicitYield { content_items } => Ok(RuntimeResponse::ExplicitYield {
            cell_id: cell_id.clone(),
            content_items: content_items.into_iter().map(output_item).collect(),
        }),
        runtime::CellEvent::Completed {
            content_items,
            error_text,
            output_loss,
        } => Ok(RuntimeResponse::Result {
            cell_id: cell_id.clone(),
            content_items: content_items.into_iter().map(output_item).collect(),
            error_text,
            output_loss,
            stored_keys: None,
        }),
        runtime::CellEvent::Terminated { content_items } => Ok(RuntimeResponse::Terminated {
            cell_id: cell_id.clone(),
            content_items: content_items.into_iter().map(output_item).collect(),
        }),
    }
}

fn output_item(item: runtime::OutputItem) -> FunctionCallOutputContentItem {
    match item {
        runtime::OutputItem::Text { text } => FunctionCallOutputContentItem::InputText { text },
        runtime::OutputItem::AttributedText { text, attribution } => {
            FunctionCallOutputContentItem::AttributedText {
                text,
                attribution: *attribution,
            }
        }
        runtime::OutputItem::Image { image_url, detail } => {
            FunctionCallOutputContentItem::InputImage {
                image_url,
                detail: detail.map(|detail| match detail {
                    runtime::ImageDetail::Auto => ImageDetail::Auto,
                    runtime::ImageDetail::Low => ImageDetail::Low,
                    runtime::ImageDetail::High => ImageDetail::High,
                    runtime::ImageDetail::Original => ImageDetail::Original,
                }),
            }
        }
    }
}

pub(super) fn wait_outcome(
    cell_id: CellId,
    result: Result<runtime::CellEvent, runtime::Error>,
) -> Result<WaitOutcome, String> {
    match result {
        Ok(event) => Ok(WaitOutcome::LiveCell(runtime_response(&cell_id, event)?)),
        Err(runtime::Error::MissingCell(_) | runtime::Error::ClosedCell(_)) => {
            Ok(WaitOutcome::MissingCell(missing_cell_response(cell_id)))
        }
        Err(error) => Err(error.to_string()),
    }
}

pub(super) fn missing_cell_response(cell_id: CellId) -> RuntimeResponse {
    RuntimeResponse::Result {
        error_text: Some(runtime::unavailable_result(cell_id.as_str(), runtime::TerminalState::Unknown).to_string()),
        output_loss: None,
        stored_keys: None,
        cell_id,
        content_items: Vec::new(),
    }
}
