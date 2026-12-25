//! Owns stopping the processor while clients can still answer it.

use super::live_connections::LiveConnections;
use crate::APP_SERVER_LOG_TARGET;
use crate::connection::ConnectionCleanupTasks;
use crate::connection::OutboundControlEvent;
use crate::connection::retire_standalone_connection;
use crate::shutdown::ShutdownSignal;
use crate::shutdown::ShutdownState;
use crate::thread_attachment::ThreadAttachments;
use crate::transport::TransportEvent;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_rollout::state_integration::StateDbHandle;
use std::future::Future;
use std::io::Result as IoResult;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::warn;

pub(super) struct ProcessorDrain<'a> {
    pub(super) shutdown_state: &'a mut ShutdownState,
    pub(super) shutdown_signal_wait:
        Pin<&'a mut (dyn Future<Output = IoResult<ShutdownSignal>> + Send)>,
    pub(super) graceful_signal_restart_enabled: bool,
    pub(super) live: &'a mut LiveConnections,
    pub(super) transport_event_rx: &'a mut mpsc::Receiver<TransportEvent>,
    pub(super) thread_attachments: &'a mut ThreadAttachments,
    pub(super) client_output_writer: &'a mut JoinHandle<()>,
    pub(super) backfill_state_db: Option<&'a StateDbHandle>,
    pub(super) single_client_mode: bool,
    pub(super) receive_cleanup_replies: bool,
}

impl ProcessorDrain<'_> {
    /// Returns whether every thread of a single-client server shut down cleanly.
    pub(super) async fn run(self) -> bool {
        let Self {
            shutdown_state,
            shutdown_signal_wait,
            graceful_signal_restart_enabled,
            live,
            transport_event_rx,
            thread_attachments,
            client_output_writer,
            backfill_state_db,
            single_client_mode,
            receive_cleanup_replies,
        } = self;
        let LiveConnections {
            connections,
            connection_cleanup_tasks,
            processor,
            outbound_control_tx,
            ..
        } = live;
        let drain_output = shutdown_state.requested();
        let prepare_cleanup = async {
            processor.clear_runtime_references().await;
            thread_attachments.shutdown().await;
        };
        let graceful_preparation = if receive_cleanup_replies {
            Some(prepare_cleanup)
        } else {
            prepare_cleanup.await;
            None
        };
        let mut stdio_producers_drained = false;
        shutdown_state
            .finish_cleanup(
                async {
                    let closing_sessions = connections
                        .values()
                        .map(|connection_state| Arc::clone(&connection_state.session))
                        .collect::<Vec<_>>();
                    if receive_cleanup_replies {
                        // Stop previously queued RPCs before cutting over to reply-only
                        // ingress. Close the task gate, not the live peer's writer.
                        for session in &closing_sessions {
                            session.rpc_gate.close().await;
                        }
                        processor.stop_server_request_publication();
                    }
                    let cleanup = async {
                        if let Some(preparation) = graceful_preparation {
                            preparation.await;
                        }
                        processor.cancel_active_login().await;
                        futures::future::join_all(
                            closing_sessions.iter().map(|session| session.rpc_gate.shutdown()),
                        )
                        .await;
                        connection_cleanup_tasks.drain().await;
                        processor.drain_background_tasks().await;
                        let threads_drained = if single_client_mode {
                            processor.shutdown_threads_with_result().await.is_ok()
                        } else {
                            processor.shutdown_threads().await;
                            false
                        };
                        processor.wait_for_background_tasks().await;
                        // Hand back an active rollout-index claim so the next process resumes
                        // from its checkpoint instead of waiting out the lease, as exec does.
                        if let Some(state_db) = backfill_state_db {
                            state_db.stop_backfill_worker().await;
                        }
                        threads_drained
                    };
                    tokio::pin!(cleanup);
                    // Closures observed here can unblock the gate drain above. Track
                    // them separately from the pre-cutover workers it already joins.
                    let mut retirements = ConnectionCleanupTasks::new();
                    let mut ingress_open = receive_cleanup_replies;
                    let threads_drained = loop {
                        tokio::select! {
                            biased;
                            drained = &mut cleanup => break drained,
                            event = transport_event_rx.recv(), if ingress_open => {
                                let Some(event) = event else {
                                    ingress_open = false;
                                    continue;
                                };
                                match event {
                                    TransportEvent::IncomingMessage { connection_id, message, _ingress_permit }
                                        if connections.get(&connection_id)
                                            .is_some_and(|connection| !connection.disconnect.is_cancelled()) =>
                                    {
                                        match message {
                                            JSONRPCMessage::Response(response) => {
                                                processor.process_response(connection_id, response).await;
                                            }
                                            JSONRPCMessage::Error(error) => {
                                                processor.process_error(connection_id, error).await;
                                            }
                                            JSONRPCMessage::Request(_) | JSONRPCMessage::Notification(_) => {}
                                        }
                                    }
                                    TransportEvent::ConnectionClosed { connection_id } => {
                                        if let Some(connection) = connections.remove(&connection_id) {
                                            let _ = retire_standalone_connection(
                                                connection_id,
                                                connection,
                                                processor,
                                                outbound_control_tx,
                                                &mut retirements,
                                                /*cleanup_complete*/ None,
                                            ).await;
                                        }
                                    }
                                    TransportEvent::ConnectionOpened {
                                        disconnect_sender: Some(disconnect), ..
                                    } => disconnect.cancel(),
                                    TransportEvent::ConnectionOpened { disconnect_sender: None, .. }
                                    | TransportEvent::IncomingMessage { .. }
                                    | TransportEvent::RequestRejected { .. } => {}
                                }
                            }
                        }
                    };
                    retirements.drain().await;
                    processor.finish_shutdown_delivery().await;
                    stdio_producers_drained = threads_drained;
                    if drain_output {
                        // The router still owns accepted output and per-peer delivery.
                        // Let it retire writers after draining, under the shared deadline.
                        let _ = outbound_control_tx.send(OutboundControlEvent::DrainOutput).await;
                    }
                    if let Err(error) = client_output_writer.await {
                        warn!(target: APP_SERVER_LOG_TARGET, %error, "client output observation task failed");
                    }
                },
                async {
                    if graceful_signal_restart_enabled {
                        shutdown_signal_wait.await
                    } else {
                        std::future::pending().await
                    }
                },
            )
            .await;
        stdio_producers_drained
    }
}
