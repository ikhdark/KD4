use crate::APP_SERVER_LOG_TARGET;
use crate::AppServerTransport;
use crate::connection::ConnectionCleanupTasks;
use crate::connection::OutboundControlEvent;
use crate::connection::prepare_connection;
use crate::connection::process_connection_request;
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
use crate::transport;
use crate::transport::CHANNEL_CAPACITY;
use crate::transport::ConnectionOrigin;
use crate::transport::ConnectionState;
use crate::transport::TransportEvent;
use codex_app_server_handlers::MessageProcessor;
use codex_app_server_protocol_types::ClientOutputObservation;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::OverloadReason;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::overloaded_error;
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
        let mut connections = HashMap::<ConnectionId, Arc<ConnectionState>>::new();
        let mut connection_cleanup_tasks = ConnectionCleanupTasks::new();
        // Best-effort client observations must not block the shared RPC ingress
        // or consume the admission budget of the runtime-async evidence lane.
        let (client_output_tx, mut client_output_rx) =
            mpsc::channel::<(u64, ConnectionId, ClientOutputObservation)>(256);
        let mut client_output_loss_reported = false;
        let client_output_shutdown = force_shutdown_token.clone();
        let mut client_output_writer = tokio::spawn(async move {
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
        // Initialization watchdogs share `connection_cleanup_tasks`; release them
        // when the loop exits so shutdown cleanup does not wait out their timer.
        let init_watchdog_shutdown = CancellationToken::new();
        let remote_control_status_rx = remote_control_handle.status_receiver();
        let remote_status_publication = Arc::new(tokio::sync::Mutex::new(()));
        {
            // Watch coalesces status changes while the bounded output owner is
            // congested. No status send can hold the shared ingress dispatcher.
            let mut status_rx = remote_control_status_rx.clone();
            let outgoing = Arc::clone(&initialize_notification_sender);
            let stop = init_watchdog_shutdown.clone();
            let publication = Arc::clone(&remote_status_publication);
            #[expect(
                clippy::await_holding_invalid_type,
                reason = "Status changes hold publication ownership until sent so initial snapshots cannot interleave"
            )]
            connection_cleanup_tasks.spawn(async move {
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => break,
                        changed = status_rx.changed() => if changed.is_err() { break; },
                    }
                    let _publication = tokio::select! {
                        _ = stop.cancelled() => break,
                        guard = publication.lock() => guard,
                    };
                    let status = status_rx.borrow_and_update().clone();
                    tokio::select! {
                        _ = stop.cancelled() => break,
                        _ = outgoing.send_server_notification(ServerNotification::RemoteControlStatusChanged(status)) => {},
                    }
                }
            });
        }
        let transport_shutdown_token = transport_shutdown_token.clone();
        let force_shutdown_token = force_shutdown_token.clone();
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
                connection_cleanup_tasks.reap_ready();
                let running_turn_count = {
                    let running_turn_count = running_turn_count_rx.borrow();
                    *running_turn_count
                };
                if matches!(
                    shutdown_state.update(running_turn_count, connections.len()),
                    ShutdownAction::Finish
                ) {
                    break ProcessorExit::ShutdownRequested;
                }

                tokio::select! {
                    _ = transport_shutdown_token.cancelled() => break ProcessorExit::OutboundDeliveryFailed,
                    _ = caller_cancelled.cancelled(), if !shutdown_state.requested() => {
                        shutdown_state.on_signal(
                            ShutdownSignal::Forceable, connections.len(), running_turn_count,
                        );
                        processor.begin_drain();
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
                        shutdown_state.on_signal(signal, connections.len(), running_turn_count);
                        processor.begin_drain();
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
                                // Each live connection reserves room for its eventual
                                // close cleanup. Saturation rejects only new opens;
                                // completion controls and retirement remain admitted.
                                if connection_cleanup_tasks.len()
                                    .saturating_add(connections.len())
                                    .saturating_add(3) > 4 * CHANNEL_CAPACITY
                                {
                                    if let Some(disconnect) = disconnect_sender {
                                        disconnect.cancel();
                                    } else {
                                        transport_shutdown_token.cancel();
                                    }
                                    continue;
                                }
                                let (mut connection, outbound_opened) = prepare_connection(
                                    connection_id,
                                    origin,
                                    writer,
                                    disconnect_sender.clone(),
                                    transport_shutdown_token.clone(),
                                );
                                if matches!(origin, ConnectionOrigin::WebSocket)
                                    && let Some(disconnect) = disconnect_sender.as_ref()
                                {
                                    let disconnect = disconnect.clone();
                                    let initialized = Arc::clone(&connection.outbound_initialized);
                                    let watchdog_shutdown = init_watchdog_shutdown.clone();
                                    connection_cleanup_tasks.spawn(async move {
                                        tokio::select! {
                                            _ = disconnect.cancelled() => {},
                                            _ = watchdog_shutdown.cancelled() => {},
                                            _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                                                if !initialized.load(std::sync::atomic::Ordering::Acquire) { disconnect.cancel(); }
                                            }
                                        }
                                    });
                                }
                                match outbound_control_tx.try_send(outbound_opened) {
                                    Ok(()) => {},
                                    Err(mpsc::error::TrySendError::Full(_)) => {
                                        // Dropping the unopened outbound state retires only
                                        // this connection; never await a congested router.
                                        connection.disconnect.cancel();
                                        continue;
                                    }
                                    Err(mpsc::error::TrySendError::Closed(_)) => break ProcessorExit::OutboundRouterClosed,
                                }
                                let (ingress, mut requests) = transport::ConnectionRequestIngress::channel();
                                connection.request_ingress = Some(ingress);
                                let connection = Arc::new(connection);
                                let worker_connection = Arc::clone(&connection);
                                let worker_processor = Arc::clone(&processor);
                                let outgoing = Arc::clone(&initialize_notification_sender);
                                // Rejections can arrive before the request worker's first poll.
                                // Register the route before the dispatcher can consume them.
                                outgoing.connection_opened_with_runtime(
                                    connection_id,
                                    origin,
                                    Arc::clone(&connection.outbound_initialized),
                                    connection.disconnect.clone(),
                                ).await;
                                let worker_transport = transport.clone();
                                let status_rx = remote_control_status_rx.clone();
                                let status_publication = Arc::clone(&remote_status_publication);
                                let disconnect_on_exit = worker_connection.disconnect.clone().drop_guard();
                                connection_cleanup_tasks.spawn(async move {
                                    // This guard also runs during unwinding or before
                                    // the worker's first poll if it is aborted.
                                    let disconnect_on_exit = disconnect_on_exit;
                                    let cancelled = worker_connection.session.rpc_gate.cancellation_token();
                                    loop {
                                        let next = tokio::select! {
                                            biased;
                                            _ = cancelled.cancelled() => break,
                                            next = requests.recv() => next,
                                        };
                                        let Some(queued) = next else { break; };
                                        tokio::select! {
                                            biased;
                                            _ = cancelled.cancelled() => break,
                                            _ = process_connection_request(
                                                &worker_processor, &outgoing, connection_id,
                                                queued.request, &worker_transport, &worker_connection,
                                                &status_rx, &status_publication,
                                            ) => {},
                                        }
                                        drop(queued._credit);
                                    }
                                    // Planned gate retirement must not preempt terminal
                                    // write receipts; failure/unwind still drops the guard.
                                    disconnect_on_exit.disarm();
                                });
                                connections.insert(connection_id, connection);
                            }
                            TransportEvent::ConnectionClosed { connection_id } => {
                                let Some(connection_state) = connections.remove(&connection_id) else {
                                    continue;
                                };
                                let is_last_connection = shutdown_when_no_connections && connections.is_empty();
                                let cleanup_complete = is_last_connection.then(|| {
                                    let (tx, rx) = oneshot::channel();
                                    last_connection_cleanup = Some((connection_id, rx));
                                    tx
                                });
                                if !retire_standalone_connection(
                                    connection_id,
                                    connection_state,
                                    &processor,
                                    &outbound_control_tx,
                                    &mut connection_cleanup_tasks,
                                    cleanup_complete,
                                ).await {
                                    break ProcessorExit::OutboundRouterClosed;
                                }
                                if is_last_connection {
                                    break ProcessorExit::LastConnectionClosed;
                                }
                            }
                            TransportEvent::RequestRejected { connection_id, request_id, error } => {
                                initialize_notification_sender.send_unregistered_error(
                                    ConnectionRequestId { connection_id, request_id },
                                    error,
                                ).await;
                            }
                            TransportEvent::IncomingMessage { connection_id, message, _ingress_permit } => {
                                match message {
                                    JSONRPCMessage::Request(request) => {
                                        let Some(connection) = connections.get(&connection_id) else {
                                            warn!(target: APP_SERVER_LOG_TARGET, "dropping request from unknown connection: {connection_id:?}");
                                            continue;
                                        };
                                        let Some(ingress) = connection.request_ingress.as_ref() else {
                                            connection.disconnect.cancel();
                                            continue;
                                        };
                                        match ingress.try_send(request) {
                                            Ok(()) => {},
                                            Err(mpsc::error::TrySendError::Full(request)) => {
                                                // Reject only this unadmitted request. Reuse the
                                                // bounded rejection owner, including ID collision
                                                // and delivery-failure handling, without stalling
                                                // the shared dispatcher or canceling other turns.
                                                initialize_notification_sender.send_unregistered_error(
                                                    ConnectionRequestId {
                                                        connection_id,
                                                        request_id: request.id,
                                                    },
                                                    overloaded_error(
                                                        OverloadReason::TransportIngress,
                                                        "Server overloaded; retry later.",
                                                    ),
                                                ).await;
                                            }
                                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                                connection.disconnect.cancel();
                                            }
                                        }
                                    }
                                    JSONRPCMessage::Response(response) => {
                                        if !connections.contains_key(&connection_id) {
                                            warn!(target: APP_SERVER_LOG_TARGET, "dropping response from unknown connection: {connection_id:?}");
                                            continue;
                                        }
                                        processor.process_response(connection_id, response).await;
                                    }
                                    JSONRPCMessage::Notification(notification) => {
                                        if !connections.contains_key(&connection_id) {
                                            warn!(target: APP_SERVER_LOG_TARGET, "dropping notification from unknown connection: {connection_id:?}");
                                            continue;
                                        }
                                        if notification.method == "diagnostics/clientOutput" {
                                            if let Some(params) = notification.params
                                                && let Ok(observation) =
                                                    serde_json::from_value::<ClientOutputObservation>(params)
                                                && observation.valid()
                                                && let Ok(received_ns) = u64::try_from(
                                                    codex_protocol::timing::process_monotonic_ns(),
                                                )
                                                && client_output_tx
                                                    .try_send((received_ns, connection_id, observation))
                                                    .is_err()
                                                && !client_output_loss_reported
                                            {
                                                client_output_loss_reported = true;
                                                warn!(target: APP_SERVER_LOG_TARGET, "client output observation queue unavailable; capture may be incomplete");
                                            }
                                        } else {
                                            processor
                                                .process_notification(connection_id, notification)
                                                .await;
                                        }
                                    }
                                    JSONRPCMessage::Error(err) => {
                                        if !connections.contains_key(&connection_id) {
                                            warn!(target: APP_SERVER_LOG_TARGET, "dropping error from unknown connection: {connection_id:?}");
                                            continue;
                                        }
                                        processor.process_error(connection_id, err).await;
                                    }
                                }
                            }
                        }
                    }
                    _ = connection_cleanup_tasks.reap_next() => {}
                    result = thread_attachment_tasks.join_next(), if !thread_attachment_tasks.is_empty() => {
                        match result {
                            Some(Ok(keep_listening)) => listen_for_threads = keep_listening,
                            Some(Err(error)) => warn!(target: APP_SERVER_LOG_TARGET, %error, "thread listener attachment worker failed"),
                            None => {}
                        }
                    }
                    created = thread_created_rx.recv(), if listen_for_threads && thread_attachment_tasks.is_empty() => {
                        let initialized_connection_ids = connections
                            .iter()
                            .filter_map(|(connection_id, connection_state)| {
                                connection_state
                                    .session
                                    .initialized()
                                    .then_some(*connection_id)
                            })
                            .collect();
                        let processor = Arc::clone(&processor);
                        thread_attachment_tasks.spawn(async move {
                            processor.handle_thread_created_event(created, initialized_connection_ids).await
                        });
                    }
                }
            };

            drop(client_output_tx);
            init_watchdog_shutdown.cancel();
            let drain_output = shutdown_state.requested();
            let receive_cleanup_replies =
                exit_reason == ProcessorExit::ShutdownRequested && !shutdown_state.forced();
            let prepare_cleanup = async {
                processor.clear_runtime_references().await;
                thread_attachment_tasks.shutdown().await;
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
                            if let Some(state_db) = backfill_state_db.as_ref() {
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
                                                    &processor,
                                                    &outbound_control_tx,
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
                        if let Err(error) = (&mut client_output_writer).await {
                            warn!(target: APP_SERVER_LOG_TARGET, %error, "client output observation task failed");
                        }
                    },
                    async {
                        if graceful_signal_restart_enabled {
                            shutdown_signal_wait.as_mut().await
                        } else {
                            std::future::pending().await
                        }
                    },
                )
                .await;
            if shutdown_state.forced() {
                shutdown_timed_out.store(
                    shutdown_state.timed_out,
                    std::sync::atomic::Ordering::Release,
                );
                connection_cleanup_tasks.abort();
                transport_shutdown_token.cancel();
                force_shutdown_token.cancel();
                client_output_writer.abort();
            }
            info!(
                target: APP_SERVER_LOG_TARGET,
                exit_reason = exit_reason.as_str(),
                remaining_connection_count = connections.len(),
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
