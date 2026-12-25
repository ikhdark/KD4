//! Owns routing replies and server requests to an embedded client.

use std::collections::HashMap;

use super::IN_PROCESS_CONNECTION_ID;
use super::negotiated_output::NegotiatedOutput;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::OutgoingEnvelope;
use crate::outgoing_message::QueuedOutgoingMessage;
use crate::transport::OutboundConnectionState;
use crate::transport::route_outgoing_envelope;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub(super) fn spawn_response_lane(
    mut outgoing_rx: mpsc::Receiver<OutgoingEnvelope>,
    writer_tx: mpsc::Sender<QueuedOutgoingMessage>,
    delivery_failure: &CancellationToken,
    outbound: &NegotiatedOutput,
) -> JoinHandle<()> {
    let mut outbound_connections = HashMap::<ConnectionId, OutboundConnectionState>::new();
    outbound_connections.insert(
        IN_PROCESS_CONNECTION_ID,
        outbound.connection_state(writer_tx, delivery_failure),
    );
    let outbound_shutdown = delivery_failure.clone();
    tokio::spawn(async move {
        let _worker_owner = outbound_shutdown.clone().drop_guard();
        let mut delivery_tasks = tokio::task::JoinSet::new();
        loop {
            let envelope = tokio::select! {
                _ = outbound_shutdown.cancelled() => break,
                envelope = outgoing_rx.recv() => match envelope {
                    Some(envelope) => envelope,
                    None => break,
                },
            };
            route_outgoing_envelope(&mut outbound_connections, envelope, &mut delivery_tasks)
                .await;
        }
    })
}
