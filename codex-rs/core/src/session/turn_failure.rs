//! Owns reporting an error that changes a turn's status.

use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_analytics::TurnCodexErrorFact;
use crate::session::*;

pub(crate) async fn emit_status_affecting_turn_error(
    sess: &Session,
    turn_context: &TurnContext,
    kind: &'static str,
    message: impl Into<String>,
) {
    sess.publish_turn_error(turn_context, CodexErrorInfo::Other, message.into())
        .await;
    sess.note_steering(turn_context, "error", kind).await;
}

impl Session {
    /// Extensions learn of the error before clients do.
    pub(in crate::session) async fn publish_turn_error(
        &self,
        turn_context: &TurnContext,
        error: CodexErrorInfo,
        message: String,
    ) {
        self.emit_turn_error_lifecycle(turn_context, error.clone())
            .await;
        self.send_event(
            turn_context,
            EventMsg::Error(ErrorEvent {
                message,
                codex_error_info: Some(error),
            }),
        )
        .await;
    }

    /// Record a terminal CodexErr before the app-server completion notification is reduced.
    pub(crate) fn track_turn_codex_error(&self, turn_context: &TurnContext, error: &CodexErr) {
        self.services
            .analytics_events_client
            .track_turn_codex_error(TurnCodexErrorFact::from_codex_err(
                self.thread_id.to_string(),
                turn_context.sub_id.clone(),
                error,
            ));
    }

    /// Report a terminal failure only after the caller has ruled out retry or
    /// cancellation. Explicitly tailored user-facing errors remain separate.
    pub(in crate::session) async fn report_turn_codex_error(&self, turn_context: &TurnContext, error: &CodexErr) {
        self.track_turn_codex_error(turn_context, error);
        self.publish_turn_error(
            turn_context,
            error.to_codex_protocol_error(),
            error.to_error_event(None).message,
        )
        .await;
    }
}
