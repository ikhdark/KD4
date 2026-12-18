use crate::error_code::internal_error;
use codex_app_server_protocol_types::JSONRPCErrorError;

pub(crate) const TURN_TRANSITION_PENDING_REQUEST_ERROR_REASON: &str = "turnTransition";

pub(crate) const NO_ACTIVE_AUTHORIZED_CONNECTIONS_ERROR: &str =
    "client request canceled because no active authorized connections are available";
pub(crate) const NO_INITIALIZED_CONNECTIONS_ERROR: &str =
    "client request canceled because no initialized connections are available";
pub(crate) const ALL_AUTHORIZED_CONNECTIONS_DISCONNECTED_ERROR: &str =
    "client request canceled because all authorized connections disconnected";
pub(crate) const ALL_AUTHORIZED_CONNECTION_SENDS_FAILED_ERROR: &str =
    "client request canceled because delivery failed for all authorized connections";
/// The request owner could not deliver or lost all eligible connections.
pub fn client_request_unavailable(error: &JSONRPCErrorError) -> bool {
    error.code == crate::error_code::INTERNAL_ERROR_CODE
        && matches!(
            error.message.as_str(),
            NO_ACTIVE_AUTHORIZED_CONNECTIONS_ERROR
                | NO_INITIALIZED_CONNECTIONS_ERROR
                | ALL_AUTHORIZED_CONNECTIONS_DISCONNECTED_ERROR
                | ALL_AUTHORIZED_CONNECTION_SENDS_FAILED_ERROR
        )
}

pub(crate) fn turn_transition_error() -> JSONRPCErrorError {
    let mut error = internal_error(
        "client request resolved because the turn state was changed",
    );
    error.data = Some(serde_json::json!({
        "reason": TURN_TRANSITION_PENDING_REQUEST_ERROR_REASON,
    }));
    error
}

pub fn is_turn_transition_server_request_error(error: &JSONRPCErrorError) -> bool {
    error
        .data
        .as_ref()
        .and_then(|data| data.get("reason"))
        .and_then(serde_json::Value::as_str)
        == Some(TURN_TRANSITION_PENDING_REQUEST_ERROR_REASON)
}

