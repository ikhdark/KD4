//! Owns announcing a turn's start and bounding the extensions' thread start.

use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnStartedEvent;
use futures::FutureExt;
use std::panic::AssertUnwindSafe;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

const THREAD_START_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

impl Session {
    pub(crate) async fn emit_turn_started(&self, turn_context: &TurnContext) {
        let event = EventMsg::TurnStarted(TurnStartedEvent {
            turn_id: turn_context.sub_id.clone(),
            trace_id: turn_context.trace_id.clone(),
            started_at: turn_context.turn_timing_state.started_at_unix_secs().await,
            model_context_window: turn_context.model_context_window(),
        });
        self.send_event(turn_context, event).await;
    }

    pub(crate) async fn run_thread_start_lifecycle(
        phase: impl std::future::Future<Output = ()>,
    ) -> Result<(), codex_protocol::error::CodexErr> {
        // One deadline for the ordered phase; dropping the caller or timing
        // out drops the active callback, not a detached initialization task.
        match tokio::time::timeout(THREAD_START_BUDGET, AssertUnwindSafe(phase).catch_unwind()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) | Err(_) => Err(codex_protocol::error::CodexErr::Fatal(
                "Extension thread startup failed or exceeded its 30 second phase deadline."
                    .to_string(),
            )),
        }
    }
}
