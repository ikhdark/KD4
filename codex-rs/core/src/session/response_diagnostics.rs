//! Owns telling clients what the provider reported about a response.

use codex_protocol::protocol::ModelVerification;
use codex_protocol::protocol::ModelVerificationEvent;
use codex_protocol::protocol::StreamErrorEvent;
use codex_protocol::protocol::TurnModerationMetadataEvent;

use crate::session::*;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use std::sync::Arc;
use tracing::info;

impl Session {
    pub(in crate::session) async fn send_response_diagnostic(
        &self,
        turn_context: &TurnContext,
        msg: EventMsg,
        attempt: Option<&crate::client_common::ResponseAttemptIdentity>,
    ) {
        if let Err(error) = self
            .append_dispatch_diagnostic(
                &turn_context.sub_id,
                &msg,
                attempt.map(|identity| identity.physical_attempt_id.as_str()),
                Some(&turn_context.sub_id),
            )
            .await
        {
            error!(target: "codex_core::session", "failed to queue response diagnostic: {error:#}");
        }
        let post_dispatch = self
            .send_event_before_post_dispatch(turn_context, msg, false, None)
            .await;
        self.finish_prepared_event_dispatch(turn_context, post_dispatch)
            .await;
    }

    pub(in crate::session) async fn maybe_warn_on_server_model_mismatch(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        server_model: String,
        attempt: Option<&crate::client_common::ResponseAttemptIdentity>,
    ) -> bool {
        let requested_model = &turn_context.model_info.slug;
        if server_model.eq_ignore_ascii_case(requested_model) {
            info!(target: "codex_core::session", "server reported model {server_model} (matches requested model)");
            return false;
        }

        // A model name alone does not establish a reroute or its cause: the
        // provider may be reporting a canonical name for the requested alias.
        warn!(target: "codex_core::session", "server reported model {server_model} while requested model was {requested_model}");
        self.send_response_diagnostic(
            turn_context,
            EventMsg::Warning(WarningEvent {
                message: format!(
                    "The server reported model {server_model} for a request for {requested_model}."
                ),
            }),
            attempt,
        )
        .await;
        true
    }

    pub(crate) async fn emit_model_verification(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        verifications: Vec<ModelVerification>,
        attempt: Option<&crate::client_common::ResponseAttemptIdentity>,
    ) {
        self.send_response_diagnostic(
            turn_context,
            EventMsg::ModelVerification(ModelVerificationEvent { verifications }),
            attempt,
        )
        .await;
    }

    pub(crate) async fn emit_turn_moderation_metadata(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        metadata: TurnModerationMetadataEvent,
    ) {
        self.send_event(turn_context, EventMsg::TurnModerationMetadata(metadata))
            .await;
    }

    pub(crate) async fn notify_stream_error(
        &self,
        turn_context: &TurnContext,
        message: impl Into<String>,
        codex_error: CodexErr,
    ) {
        // This event announces an active retry, not a terminal failure. Keep
        // model-switch advice for the final error after recovery is exhausted.
        let additional_details = if matches!(&codex_error, CodexErr::ServerOverloaded { .. }) {
            "Selected model is temporarily at capacity. Retrying automatically; your turn is still active."
                .to_string()
        } else {
            // Provider/transport Display values can contain URLs, echoed headers
            // or credentials. Retry diagnostics retain only the typed cause.
            format!("Retry trigger: {:?}. Provider details redacted.", crate::responses_retry::retry_trigger(&codex_error))
        };
        let codex_error_info = CodexErrorInfo::ResponseStreamDisconnected {
            http_status_code: codex_error.http_status_code_value(),
        };
        let event = EventMsg::StreamError(StreamErrorEvent {
            message: message.into(),
            codex_error_info: Some(codex_error_info),
            additional_details: Some(additional_details),
        });
        self.send_event(turn_context, event).await;
    }
}

pub(super) async fn publish_provider_notices(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    snapshot: codex_protocol::protocol::RateLimitSnapshot,
) {
    sess.update_rate_limits(turn_context, snapshot).await;
}
