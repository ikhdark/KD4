//! Owns passing on what the model service reports about the model behind a turn.

use codex_app_server_protocol_types::ModelReroutedNotification;
use codex_app_server_protocol_types::ModelSafetyBufferingUpdatedNotification;
use codex_app_server_protocol_types::ModelVerificationNotification;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::TurnModerationMetadataNotification;
use codex_protocol::ThreadId;
use codex_protocol::protocol::ModelRerouteEvent;
use codex_protocol::protocol::ModelVerificationEvent;
use codex_protocol::protocol::SafetyBufferingEvent;
use codex_protocol::protocol::TurnModerationMetadataEvent;

use crate::outgoing_message::ThreadScopedOutgoingMessageSender;

pub(super) async fn publish_model_reroute(
    event: ModelRerouteEvent,
    event_turn_id: String,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let notification = ModelReroutedNotification {
        thread_id: conversation_id.to_string(),
        turn_id: event_turn_id,
        from_model: event.from_model,
        to_model: event.to_model,
        reason: event.reason.into(),
    };
    outgoing
        .send_server_notification(ServerNotification::ModelRerouted(notification))
        .await;
}

pub(super) async fn publish_model_verification(
    event: ModelVerificationEvent,
    event_turn_id: String,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let notification = ModelVerificationNotification {
        thread_id: conversation_id.to_string(),
        turn_id: event_turn_id,
        verifications: event.verifications.into_iter().map(Into::into).collect(),
    };
    outgoing
        .send_server_notification(ServerNotification::ModelVerification(notification))
        .await;
}

pub(super) async fn publish_moderation_metadata(
    event: TurnModerationMetadataEvent,
    event_turn_id: String,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let notification = TurnModerationMetadataNotification {
        thread_id: conversation_id.to_string(),
        turn_id: event_turn_id,
        metadata: event.metadata,
    };
    outgoing
        .send_server_notification(ServerNotification::TurnModerationMetadata(notification))
        .await;
}

pub(super) async fn publish_safety_buffering(
    event: SafetyBufferingEvent,
    event_turn_id: String,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let notification = ModelSafetyBufferingUpdatedNotification {
        thread_id: conversation_id.to_string(),
        turn_id: event_turn_id,
        model: event.model,
        use_cases: event.use_cases,
        reasons: event.reasons,
        show_buffering_ui: event.show_buffering_ui,
        faster_model: event.faster_model,
    };
    outgoing
        .send_server_notification(ServerNotification::ModelSafetyBufferingUpdated(
            notification,
        ))
        .await;
}
