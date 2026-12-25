//! Owns recording the output that a client reports it displayed.

use crate::APP_SERVER_LOG_TARGET;
use crate::outgoing_message::ConnectionId;
use codex_app_server_protocol_types::ClientOutputObservation;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Dropping it ends the writer once the queued observations are recorded.
pub(super) struct ClientOutputRecorder {
    client_output_tx: mpsc::Sender<(u64, ConnectionId, ClientOutputObservation)>,
    client_output_loss_reported: bool,
}

pub(super) fn spawn_client_output_writer(
    force_shutdown_token: &CancellationToken,
) -> (ClientOutputRecorder, JoinHandle<()>) {
    // Best-effort client observations must not block the shared RPC ingress
    // or consume the admission budget of the runtime-async evidence lane.
    let (client_output_tx, mut client_output_rx) =
        mpsc::channel::<(u64, ConnectionId, ClientOutputObservation)>(256);
    let client_output_shutdown = force_shutdown_token.clone();
    let client_output_writer = tokio::spawn(async move {
        loop {
            let mut batch = Vec::with_capacity(32);
            if client_output_rx.recv_many(&mut batch, 32).await == 0 {
                break;
            }
            let shutdown = client_output_shutdown.clone();
            let result = tokio::task::spawn_blocking(move || {
                use codex_protocol::timing::observations;
                for (received_ns, connection_id, observation) in batch {
                    if shutdown.is_cancelled() {
                        break;
                    }
                    let _ = observations::record_at(
                        received_ns,
                        "client_output_acknowledged",
                        &observation.thread_id,
                        &observation.turn_id,
                        &observation.output_id,
                        serde_json::json!({
                            "connection_id": connection_id.0,
                            "source": "client_reported_not_server_verified",
                            "observation": observation,
                        }),
                    );
                }
            })
            .await;
            if let Err(error) = result {
                warn!(target: APP_SERVER_LOG_TARGET, %error, "client output observation writer stopped");
                break;
            }
        }
    });
    (
        ClientOutputRecorder {
            client_output_tx,
            client_output_loss_reported: false,
        },
        client_output_writer,
    )
}

impl ClientOutputRecorder {
    pub(super) fn record(
        &mut self,
        connection_id: ConnectionId,
        params: Option<serde_json::Value>,
    ) {
        if let Some(params) = params
            && let Ok(observation) =
                serde_json::from_value::<ClientOutputObservation>(params)
            && observation.valid()
            && let Ok(received_ns) = u64::try_from(
                codex_protocol::timing::process_monotonic_ns(),
            )
            && self.client_output_tx
                .try_send((received_ns, connection_id, observation))
                .is_err()
            && !self.client_output_loss_reported
        {
            self.client_output_loss_reported = true;
            warn!(target: APP_SERVER_LOG_TARGET, "client output observation queue unavailable; capture may be incomplete");
        }
    }
}
