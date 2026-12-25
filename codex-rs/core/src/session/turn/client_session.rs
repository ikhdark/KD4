//! Owns giving a turn its model connection.

use std::sync::Arc;

use crate::client::ModelClientSession;
use crate::responses_metadata::CodexResponsesRequestKind;
use crate::session::service_tier::service_tier_for_sampling;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

pub(super) async fn open_client_session(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    continuing_client_session: Option<ModelClientSession>,
) -> ModelClientSession {
    let mut client_session =
        continuing_client_session.unwrap_or_else(|| sess.services.model_client.new_session());
    client_session.set_turn_timing(Arc::clone(&turn_context.turn_timing_state));
    // The first turn adopts the session's startup dial however far it has got, with a
    // fresh dial behind it if that one fails or stalls. An attestation-capable client
    // disables that path but is available now, and later turns have no dial left:
    // preconnect now rather than dial serially at dispatch.
    let startup_transport = if sess.services.model_client.startup_attestation_ready_hint() {
        sess.take_session_startup_transport().await
    } else {
        None
    };
    let metadata = turn_context.turn_metadata_state.to_responses_metadata(
        sess.installation_id.clone(),
        sess.current_window_id().await,
        CodexResponsesRequestKind::Turn,
    );
    let service_tier = service_tier_for_sampling(&sess, &turn_context).await;
    if let Some(startup_transport) = startup_transport {
        client_session
            .adopt_startup_preconnect(
                startup_transport.into_dial(),
                &turn_context.model_info,
                service_tier,
                &turn_context.session_telemetry,
                &metadata,
            )
            .await;
    } else {
        client_session
            .start_websocket_preconnect(
                &turn_context.model_info,
                service_tier,
                &turn_context.session_telemetry,
                &metadata,
            )
            .await;
    }
    if !sess.has_reference_context_item().await {
        client_session
            .invalidate_provider_history_inheritance("realized context baseline is unknown");
    }
    client_session
}
