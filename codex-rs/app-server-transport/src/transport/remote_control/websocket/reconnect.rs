//! Owns when a stopped remote-control socket reconnects.

use codex_http_client::capped_backoff;
use tracing::warn;

use super::ConnectionEndReason;
use super::RemoteControlWebsocket;
use super::observation::observe_socket;
use super::super::diagnostic_remote_control_url;
use super::wait_for_policy_change;

const REMOTE_CONTROL_RECONNECT_BACKOFF_CAP: std::time::Duration =
    std::time::Duration::from_secs(30);

impl RemoteControlWebsocket {
    pub(super) async fn wait_to_reconnect_after(
        &mut self,
        connection_end_reason: ConnectionEndReason,
        socket_generation: Option<uuid::Uuid>,
    ) -> bool {
        let Some(reconnect_delay) = reconnect_delay_after_connection_end(
            connection_end_reason,
            &mut self.reconnect_attempt,
        ) else {
            return true;
        };
        observe_socket(
            socket_generation,
            "mobile_socket_reconnect_scheduled",
            serde_json::json!({
                "reason": connection_end_reason,
                "retry_delay_ms": u64::try_from(reconnect_delay.as_millis()).ok(),
            }),
        );
        warn!(
            target: super::LOG_TARGET, remote_control_url = %diagnostic_remote_control_url(&self.remote_control_url),
            installation_id = %self.installation_id,
            server_name = %self.server_name,
            reconnect_delay = ?reconnect_delay,
            "remote control websocket connection stopped; delaying reconnect"
        );
        tokio::select! {
            _ = self.shutdown_token.cancelled() => false,
            changed = self.desired_state_rx.wait_for(|state| !state.is_enabled()) => changed.is_ok(),
            changed = self.auth_change_rx.changed() => {
                if changed.is_err() {
                    return false;
                }
                self.auth_recovery = self.auth_manager.unauthorized_recovery();
                true
            }
            () = self.current_enrollment.enable_requested.notified() => {
                self.reconnect_attempt = 0;
                true
            }
            () = wait_for_policy_change(&mut self.policy_rx) => true,
            _ = tokio::time::sleep(reconnect_delay) => true,
        }
    }
}

pub(super) fn next_reconnect_delay(reconnect_attempt: &mut u64) -> std::time::Duration {
    // The stored counter is zero-based; the backoff takes the ordinal
    // reported for this attempt, including jitter on the first retry.
    let retry_number = reconnect_attempt.saturating_add(1);
    advance_reconnect_delay(reconnect_attempt, retry_number)
}

pub(super) fn advance_reconnect_delay(
    reconnect_attempt: &mut u64,
    retry_number: u64,
) -> std::time::Duration {
    let reconnect_delay = capped_backoff(
        std::time::Duration::from_millis(200),
        retry_number,
        std::time::Duration::from_secs(30),
    )
    .min(REMOTE_CONTROL_RECONNECT_BACKOFF_CAP);
    if reconnect_delay < REMOTE_CONTROL_RECONNECT_BACKOFF_CAP {
        *reconnect_attempt = (*reconnect_attempt).saturating_add(1);
    }
    reconnect_delay
}

fn reconnect_delay_after_connection_end(
    connection_end_reason: ConnectionEndReason,
    reconnect_attempt: &mut u64,
) -> Option<std::time::Duration> {
    matches!(
        connection_end_reason,
        ConnectionEndReason::ConnectionWorkerStopped
    )
    .then(|| next_reconnect_delay(reconnect_attempt))
}
