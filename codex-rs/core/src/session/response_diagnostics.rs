//! Owns telling clients what the provider reported about a response.

use codex_protocol::protocol::ModelVerification;
use codex_protocol::protocol::ModelVerificationEvent;
use codex_protocol::protocol::SafetyBufferingEvent;
use codex_protocol::protocol::StreamErrorEvent;
use codex_protocol::protocol::TurnModerationMetadataEvent;

use crate::session::*;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use std::sync::Arc;
use std::sync::atomic::Ordering;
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
    source: crate::client_common::QuotaSource,
    context: &crate::client_common::QuotaContext,
) {
    sess.update_rate_limits(turn_context, snapshot, source, context).await;
}

/// Warns at most once per turn about a server model that differs from the requested one.
pub(super) async fn warn_on_server_model_once(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    server_model: String,
    attempt_identity: Option<&crate::client_common::ResponseAttemptIdentity>,
) {
    if !turn_context
        .server_model_warning_emitted
        .load(Ordering::Relaxed)
        && sess
            .maybe_warn_on_server_model_mismatch(
                turn_context, server_model, attempt_identity,
            )
            .await
    {
        turn_context
            .server_model_warning_emitted
            .store(true, Ordering::Relaxed);
    }
}

/// Publishes the provider's model verification at most once per turn.
pub(super) async fn publish_model_verification_once(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    verifications: Vec<ModelVerification>,
    attempt_identity: Option<&crate::client_common::ResponseAttemptIdentity>,
) {
    if !turn_context
        .model_verification_emitted
        .swap(true, Ordering::Relaxed)
    {
        sess.emit_model_verification(turn_context, verifications, attempt_identity)
            .await;
    }
}

/// Publishes a safety buffering state unless this response already reported it.
pub(super) async fn publish_safety_buffering(
    sess: &Session,
    turn_context: &TurnContext,
    update: SafetyBufferingEvent,
    last_safety_buffering: &mut Option<SafetyBufferingEvent>,
    attempt_identity: Option<&crate::client_common::ResponseAttemptIdentity>,
) {
    // Scope suppression to this response, not across retries or turns.
    if last_safety_buffering.as_ref() != Some(&update) {
        *last_safety_buffering = Some(update.clone());
        sess.send_response_diagnostic(
            turn_context, EventMsg::SafetyBuffering(update), attempt_identity,
        )
            .await;
    }
}
