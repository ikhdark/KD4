//! Owns redacted diagnostic records for MCP startup.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use async_channel::Sender;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::McpStartupCompleteEvent;
use codex_protocol::protocol::McpStartupFailure;
use codex_protocol::protocol::McpStartupStatus;
use codex_protocol::protocol::McpStartupUpdateEvent;

pub type McpDiagnosticFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

pub(crate) type McpDiagnostics =
    Arc<dyn Fn(Event, Option<String>, SystemTime) -> McpDiagnosticFuture + Send + Sync>;

/// Submission and optional queued-refresh attribution for one manager startup.
pub struct McpStartupOrigin {
    pub(super) submit_id: String,
    pub(super) refresh_id: Option<String>,
    pub(super) diagnostics: Option<McpDiagnostics>,
}

impl McpStartupOrigin {
    pub fn new(submit_id: String, refresh_id: Option<String>) -> Self {
        Self {
            submit_id,
            refresh_id,
            diagnostics: None,
        }
    }

    /// Admit redacted startup and progress diagnostics before live channel
    /// delivery, without re-publishing their events. Reconnects supply the
    /// parent MCP startup attempt ID separately from the live event payload.
    /// All observations carry the producer's capture time.
    pub fn with_diagnostics(
        mut self,
        record: impl Fn(Event, Option<String>, SystemTime) -> McpDiagnosticFuture + Send + Sync + 'static,
    ) -> Self {
        self.diagnostics = Some(Arc::new(record));
        self
    }
}

impl From<String> for McpStartupOrigin {
    fn from(submit_id: String) -> Self {
        Self::new(submit_id, None)
    }
}

pub(super) async fn emit_update(
    submit_id: &str,
    tx_event: &Sender<Event>,
    diagnostics: Option<&McpDiagnostics>,
    explicit_refresh: bool,
    update: McpStartupUpdateEvent,
) {
    let event = Event {
        id: submit_id.to_owned(),
        msg: EventMsg::McpStartupUpdate(update),
    };
    record_mcp_diagnostic(diagnostics, &event, None, SystemTime::now()).await;
    crate::event_queue::send_startup_event(tx_event, event, explicit_refresh).await;
}

pub(crate) async fn record_mcp_diagnostic(
    diagnostics: Option<&McpDiagnostics>,
    event: &Event,
    parent_mcp_startup_attempt_id: Option<&str>,
    observed_at: SystemTime,
) {
    if let Some(record) = diagnostics
        && let Some(msg) = redacted_mcp_diagnostic(&event.msg)
    {
        record(
            Event {
                id: event.id.clone(),
                msg,
            },
            parent_mcp_startup_attempt_id.map(str::to_owned),
            observed_at,
        )
        .await;
    }
}

/// Persist only explicit MCP diagnostic fields. Transport-generated errors
/// and progress notes may contain URLs, credentials, or server output.
pub fn redacted_mcp_diagnostic(event: &EventMsg) -> Option<EventMsg> {
    const REDACTED_FAILURE: &str = "MCP startup failed";
    match event {
        EventMsg::McpStartupUpdate(update) => {
            let status = match &update.status {
                McpStartupStatus::Starting => McpStartupStatus::Starting,
                McpStartupStatus::Ready => McpStartupStatus::Ready,
                McpStartupStatus::Failed { .. } => McpStartupStatus::Failed {
                    error: REDACTED_FAILURE.to_owned(),
                },
                McpStartupStatus::Cancelled => McpStartupStatus::Cancelled,
            };
            Some(EventMsg::McpStartupUpdate(McpStartupUpdateEvent {
                server: update.server.clone(),
                startup_attempt_id: update.startup_attempt_id.clone(),
                refresh_id: update.refresh_id.clone(),
                status,
            }))
        }
        EventMsg::McpStartupComplete(summary) => {
            Some(EventMsg::McpStartupComplete(McpStartupCompleteEvent {
                startup_attempt_id: summary.startup_attempt_id.clone(),
                refresh_id: summary.refresh_id.clone(),
                ready: summary.ready.clone(),
                cancelled: summary.cancelled.clone(),
                failed: summary
                    .failed
                    .iter()
                    .map(|failure| McpStartupFailure {
                        server: failure.server.clone(),
                        error: REDACTED_FAILURE.to_owned(),
                    })
                    .collect(),
            }))
        }
        EventMsg::McpToolCallProgress(progress) => Some(EventMsg::McpToolCallProgress(
            codex_protocol::protocol::McpToolCallProgressEvent {
                call_id: progress.call_id.clone(),
                message: "MCP tool progress".to_owned(),
                progress: progress.progress.filter(|value| value.is_finite()),
                total: progress.total.filter(|value| value.is_finite()),
            },
        )),
        _ => None,
    }
}
