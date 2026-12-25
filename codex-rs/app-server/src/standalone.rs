mod client_message;
mod client_output;
mod drain;
mod live_connections;
mod remote_status;

use crate::APP_SERVER_LOG_TARGET;
use crate::AppServerTransport;
use crate::connection::ConnectionCleanupTasks;
use crate::connection::OutboundControlEvent;
use crate::connection::retire_standalone_connection;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::ConnectionRequestId;
use crate::outgoing_message::OutgoingMessageSender;
use crate::shutdown::NormalDrain;
use crate::shutdown::SHUTDOWN_TIMEOUT;
use crate::shutdown::ShutdownAction;
use crate::shutdown::ShutdownSignal;
use crate::shutdown::ShutdownState;
use crate::shutdown::shutdown_signal;
use crate::transport::ConnectionState;
use crate::transport::TransportEvent;
use codex_app_server_handlers::MessageProcessor;
use codex_app_server_transport::RemoteControlHandle;
use codex_rollout::state_integration::StateDbHandle;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing::warn;
use client_output::spawn_client_output_writer;
use drain::ProcessorDrain;
use live_connections::LiveConnections;
use live_connections::OutboundRouterClosed;
use remote_status::spawn_remote_status_publisher;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProcessorExit {
    ShutdownRequested,
    OutboundDeliveryFailed,
    TransportChannelClosed,
    OutboundRouterClosed,
    LastConnectionClosed,
}

impl ProcessorExit {
    fn as_str(self) -> &'static str {
        match self {
            Self::ShutdownRequested => "shutdown_requested",
            Self::OutboundDeliveryFailed => "outbound_delivery_failed",
            Self::TransportChannelClosed => "transport_channel_closed",
            Self::OutboundRouterClosed => "outbound_router_closed",
            Self::LastConnectionClosed => "last_connection_closed",
        }
    }
}

pub(super) struct ProcessorTask<'a> {
    pub(super) processor: Arc<MessageProcessor>,
    pub(super) initialize_notification_sender: Arc<OutgoingMessageSender>,
    pub(super) transport: AppServerTransport,
    pub(super) transport_event_rx: mpsc::Receiver<TransportEvent>,
    pub(super) outbound_control_tx: mpsc::Sender<OutboundControlEvent>,
    pub(super) remote_control_handle: &'a RemoteControlHandle,
    pub(super) backfill_state_db: Option<StateDbHandle>,
    pub(super) single_client_mode: bool,
    pub(super) shutdown_when_no_connections: bool,
    pub(super) graceful_signal_restart_enabled: bool,
    pub(super) caller_cancelled: CancellationToken,
    pub(super) transport_shutdown_token: &'a CancellationToken,
    pub(super) force_shutdown_token: &'a CancellationToken,
    pub(super) shutdown_timed_out: Arc<AtomicBool>,
    pub(super) shutdown_observation_tx: oneshot::Sender<futures::future::BoxFuture<'static, bool>>,
    pub(super) normal_drain_tx: oneshot::Sender<Option<NormalDrain>>,
}

impl ProcessorTask<'_> {
    pub(super) fn spawn(self) -> JoinHandle<()> {
        let Self {
            processor,
            initialize_notification_sender,
            transport,
            mut transport_event_rx,
            outbound_control_tx,
            remote_control_handle,
            backfill_state_db,
            single_client_mode,
            shutdown_when_no_connections,
            graceful_signal_restart_enabled,
            caller_cancelled,
            transport_shutdown_token,
            force_shutdown_token,
            shutdown_timed_out,
            shutdown_observation_tx,
            normal_drain_tx,
        } = self;
        let mut thread_created_rx = processor.subscribe_thread_created();
        let mut running_turn_count_rx = processor.subscribe_running_turn_count();
        let connections = HashMap::<ConnectionId, Arc<ConnectionState>>::new();
        let mut connection_cleanup_tasks = ConnectionCleanupTasks::new();
        let (mut client_output, mut client_output_writer) =
            spawn_client_output_writer(force_shutdown_token);
        let init_watchdog_shutdown = CancellationToken::new();
        let (remote_control_status_rx, remote_status_publication) = spawn_remote_status_publisher(
            &initialize_notification_sender,
            remote_control_handle,
            &mut connection_cleanup_tasks,
            &init_watchdog_shutdown,
        );
        let transport_shutdown_token = transport_shutdown_token.clone();
        let force_shutdown_token = force_shutdown_token.clone();
        let mut live = LiveConnections {
            connections,
            connection_cleanup_tasks,
            processor,
            initialize_notification_sender,
            outbound_control_tx,
            transport,
            remote_control_status_rx,
            remote_status_publication,
            init_watchdog_shutdown,
            transport_shutdown_token,
        };
        tokio::spawn(async move {
            let mut listen_for_threads = true;
            // One ordered lifecycle worker; the bounded broadcast coalesces
            // overflow into the existing lag/resync path instead of blocking ingress.
            let mut thread_attachment_tasks = tokio::task::JoinSet::new();
            let mut shutdown_state = ShutdownState::default();
            // Keep the registered listener across unrelated select branches so a pending
            // SIGTERM is not lost when transport traffic wins the race.
            let mut shutdown_signal_wait = Box::pin(shutdown_signal());
            let mut last_connection_cleanup = None;
            let exit_reason = loop {
                live.connection_cleanup_tasks.reap_ready();
                let running_turn_count = {
                    let running_turn_count = running_turn_count_rx.borrow();
                    *running_turn_count
                };
                if matches!(
                    shutdown_state.update(running_turn_count, live.connections.len()),
                    ShutdownAction::Finish
                ) {
                    break ProcessorExit::ShutdownRequested;
                }

                tokio::select! {
                    _ = live.transport_shutdown_token.cancelled() => break ProcessorExit::OutboundDeliveryFailed,
                    _ = caller_cancelled.cancelled(), if !shutdown_state.requested() => {
                        shutdown_state.on_signal(
                            ShutdownSignal::Forceable, live.connections.len(), running_turn_count,
                        );
                        live.processor.begin_drain();
                    }
                    _ = tokio::time::sleep_until(shutdown_state.deadline.unwrap_or_else(|| tokio::time::Instant::now() + SHUTDOWN_TIMEOUT)), if shutdown_state.requested() => {
                        shutdown_state.forced = true;
                        shutdown_state.timed_out = true;
                    }
                    shutdown_signal_result = &mut shutdown_signal_wait, if graceful_signal_restart_enabled && !shutdown_state.forced() && !shutdown_state.signal_listener_failed => {
                        shutdown_signal_wait.set(shutdown_signal());
                        let signal = match shutdown_signal_result {
                            Ok(signal) => signal,
                            Err(err) => {
                                warn!(target: APP_SERVER_LOG_TARGET, "failed to listen for shutdown signal during graceful restart drain: {err}");
                                shutdown_state.signal_listener_failed = true;
                                continue;
                            }
                        };
                        let running_turn_count = *running_turn_count_rx.borrow();
                        shutdown_state.on_signal(signal, live.connections.len(), running_turn_count);
                        live.processor.begin_drain();
                    }
                    // Dropping run_main requests a drain even without a signal listener.
                    changed = running_turn_count_rx.changed(), if shutdown_state.requested() => {
                        if changed.is_err() {
                            warn!(target: APP_SERVER_LOG_TARGET, "running-turn watcher closed during graceful restart drain");
                        }
                    }
                    event = transport_event_rx.recv() => {
                        let Some(event) = event else {
                            break ProcessorExit::TransportChannelClosed;
                        };
                        match event {
                            TransportEvent::ConnectionOpened {
                                connection_id,
                                origin,
                                writer,
                                disconnect_sender,
                            } => {
                                if let Err(OutboundRouterClosed) = live
                                    .open(connection_id, origin, writer, disconnect_sender)
                                    .await
                                {
                                    break ProcessorExit::OutboundRouterClosed;
                                }
                            }
                            TransportEvent::ConnectionClosed { connection_id } => {
                                let Some(connection_state) = live.connections.remove(&connection_id) else {
                                    continue;
                                };
                                let is_last_connection = shutdown_when_no_connections && live.connections.is_empty();
                                let cleanup_complete = is_last_connection.then(|| {
                                    let (tx, rx) = oneshot::channel();
                                    last_connection_cleanup = Some((connection_id, rx));
                                    tx
                                });
                                if !retire_standalone_connection(
                                    connection_id,
                                    connection_state,
                                    &live.processor,
                                    &live.outbound_control_tx,
                                    &mut live.connection_cleanup_tasks,
                                    cleanup_complete,
                                ).await {
                                    break ProcessorExit::OutboundRouterClosed;
                                }
                                if is_last_connection {
                                    break ProcessorExit::LastConnectionClosed;
                                }
                            }
                            TransportEvent::RequestRejected { connection_id, request_id, error } => {
                                live.initialize_notification_sender.send_unregistered_error(
                                    ConnectionRequestId { connection_id, request_id },
                                    error,
                                ).await;
                            }
                            TransportEvent::IncomingMessage { connection_id, message, _ingress_permit } => {
                                live.route_client_message(connection_id, message, &mut client_output)
                                    .await;
                            }
                        }
                    }
                    _ = live.connection_cleanup_tasks.reap_next() => {}
                    result = thread_attachment_tasks.join_next(), if !thread_attachment_tasks.is_empty() => {
                        match result {
                            Some(Ok(keep_listening)) => listen_for_threads = keep_listening,
                            Some(Err(error)) => warn!(target: APP_SERVER_LOG_TARGET, %error, "thread listener attachment worker failed"),
                            None => {}
                        }
                    }
                    created = thread_created_rx.recv(), if listen_for_threads && thread_attachment_tasks.is_empty() => {
                        let initialized_connection_ids = live
                            .connections
                            .iter()
                            .filter_map(|(connection_id, connection_state)| {
                                connection_state
                                    .session
                                    .initialized()
                                    .then_some(*connection_id)
                            })
                            .collect();
                        let processor = Arc::clone(&live.processor);
                        thread_attachment_tasks.spawn(async move {
                            processor.handle_thread_created_event(created, initialized_connection_ids).await
                        });
                    }
                }
            };

            drop(client_output);
            live.init_watchdog_shutdown.cancel();
            let receive_cleanup_replies =
                exit_reason == ProcessorExit::ShutdownRequested && !shutdown_state.forced();
            let stdio_producers_drained = ProcessorDrain {
                shutdown_state: &mut shutdown_state,
                shutdown_signal_wait: shutdown_signal_wait.as_mut(),
                graceful_signal_restart_enabled,
                live: &mut live,
                transport_event_rx: &mut transport_event_rx,
                thread_attachment_tasks: &mut thread_attachment_tasks,
                client_output_writer: &mut client_output_writer,
                backfill_state_db: backfill_state_db.as_ref(),
                single_client_mode,
                receive_cleanup_replies,
            }
            .run()
            .await;
            if shutdown_state.forced() {
                shutdown_timed_out.store(
                    shutdown_state.timed_out,
                    std::sync::atomic::Ordering::Release,
                );
                live.connection_cleanup_tasks.abort();
                live.transport_shutdown_token.cancel();
                force_shutdown_token.cancel();
                client_output_writer.abort();
            }
            info!(
                target: APP_SERVER_LOG_TARGET,
                exit_reason = exit_reason.as_str(),
                remaining_connection_count = live.connections.len(),
                shutdown_forced = shutdown_state.forced(),
                "processor task exited"
            );
            let normal_drain = if shutdown_state.forced() {
                None
            } else if single_client_mode
                && exit_reason == ProcessorExit::LastConnectionClosed
                && stdio_producers_drained
            {
                // ConnectionCleanupTasks logs child errors. The particular
                // producer close must have run to completion, not just joined.
                last_connection_cleanup.and_then(|(connection_id, mut cleanup)| {
                    cleanup
                        .try_recv()
                        .ok()
                        .map(|()| NormalDrain::Stdio(connection_id))
                })
            } else if !single_client_mode && exit_reason == ProcessorExit::ShutdownRequested {
                Some(NormalDrain::Restart)
            } else {
                None
            };
            let _ = normal_drain_tx.send(normal_drain);
            // Transfer the same listener and remaining budget, rather than
            // ending supervision while outbound/transport owners still drain.
            let _ = shutdown_observation_tx.send(Box::pin(async move {
                shutdown_state
                    .finish_cleanup(std::future::pending(), async {
                        if graceful_signal_restart_enabled {
                            shutdown_signal_wait.await
                        } else {
                            std::future::pending().await
                        }
                    })
                    .await;
                shutdown_state.timed_out
            }));
        })
    }
}
