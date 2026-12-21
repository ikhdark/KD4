//! One negotiated stdio connection per host process. Only this side of the
//! process boundary runs cells; delegates route nested calls back to the client.

use std::sync::Arc;

use anyhow::Result;
use codex_code_mode_protocol::ToolDefinition;
use codex_code_mode_protocol::host::MAX_CONTROL_REQUESTS;
use codex_code_mode_protocol::host::MAX_IN_FLIGHT_REQUESTS;
use codex_code_mode_protocol::host::MAX_PENDING_DELEGATE_REQUESTS;

mod catalog;
mod connection;
mod delegate;
mod dispatch;
mod peer;

const TRACE_TARGET: &str = module_path!();
use codex_code_mode_protocol::REQUEST_CANCELLED;
const MAX_ACTIVE_CELLS: usize = 128;
// Reserve a cancellation per pending delegate and a start receipt and closure
// per admitted cell, independently of the ordinary response/data slots. A full
// queue fails every session on the connection.
const OUTGOING_FRAME_CAPACITY: usize =
    2 * MAX_IN_FLIGHT_REQUESTS
    + MAX_CONTROL_REQUESTS
    + 2 * MAX_PENDING_DELEGATE_REQUESTS
    + 2 * MAX_ACTIVE_CELLS;

/// Runs one code-mode host connection over the process standard streams.
pub async fn run_stdio() -> Result<()> {
    connection::run(tokio::io::stdin(), tokio::io::stdout()).await
}

type ToolDefinitions = Arc<[ToolDefinition]>;
