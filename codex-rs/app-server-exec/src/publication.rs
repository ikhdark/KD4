//! A successor using the same client ID must not overtake terminal publication
//! on a separate route. A single FIFO lane is already ordered at admission.
use codex_app_server_protocol_types::{CommandExecResponse, JSONRPCErrorError};
use codex_app_server_rpc::outgoing_message::{
    ConnectionId, ConnectionRequestId, OutgoingMessageSender, RESOURCE_DELIVERY_TIMEOUT,
    RoutePublicationFence,
};

pub(crate) async fn published(
    outgoing: &OutgoingMessageSender,
    connection: ConnectionId,
    fence: Option<RoutePublicationFence>,
) -> bool {
    if let Some(fence) = fence
        && matches!(tokio::time::timeout(RESOURCE_DELIVERY_TIMEOUT, fence.wait()).await, Ok(true))
    {
        return true;
    }
    outgoing.fail_connection_delivery(connection).await;
    false
}

pub(crate) async fn command_terminal(
    outgoing: &OutgoingMessageSender,
    id: ConnectionRequestId,
    reusable: bool,
    result: Result<CommandExecResponse, JSONRPCErrorError>,
) {
    if !reusable || !outgoing.has_separate_notification_lane() {
        match result {
            Ok(response) => outgoing.send_response(id, response).await,
            Err(error) => outgoing.send_error(id, error).await,
        }
        return;
    }
    let connection = id.connection_id;
    let fence = match result {
        Ok(response) => outgoing.send_response_with_publication_fence(id, response).await,
        Err(error) => outgoing.send_error_with_publication_fence(id, error).await,
    };
    published(outgoing, connection, fence).await;
}
