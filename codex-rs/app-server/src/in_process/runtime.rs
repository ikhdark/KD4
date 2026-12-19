//! Owns the embedded processor, its routing tasks, and their shared shutdown sequence.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::io::Error as IoError;
use std::io::Result as IoResult;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use super::CONTROL_REQUEST_CAPACITY;
use super::InProcessClientHandle;
use super::InProcessClientMessage;
use super::InProcessClientSender;
use super::InProcessServerEvent;
use super::InProcessStartArgs;
use super::NotificationDelivery;
use super::PendingClientRequestResponse;
use super::SHUTDOWN_TIMEOUT;
use super::ServerRequestDeliveryError;
use super::TRACE_TARGET;
use super::finish_in_process_task;
use super::forward_server_notification;
use super::forward_server_request;
use super::in_process_request_is_control;
use crate::analytics::analytics_events_client_from_config;
use crate::config_manager::ConfigManager;
use crate::error_code::internal_error;
use crate::error_code::invalid_request;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::OutgoingEnvelope;
use crate::outgoing_message::OutgoingMessage;
use crate::outgoing_message::OutgoingMessageSender;
use crate::outgoing_message::QueuedOutgoingMessage;
use crate::transport::OutboundConnectionState;
use crate::transport::route_outgoing_envelope;
use codex_analytics::AppServerRpcTransport;
use codex_app_server_handlers::MessageProcessor;
use codex_app_server_handlers::MessageProcessorArgs;
use codex_app_server_protocol_types::ClientNotification;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::OverloadReason;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::overloaded_error;
use codex_app_server_rpc::connection_session::ConnectionSessionState;
use codex_app_server_transport::ControlReserveSender;
use codex_core::resolve_installation_id;
use codex_login::AuthManager;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tracing::warn;

const IN_PROCESS_CONNECTION_ID: ConnectionId = ConnectionId(0);

enum ProcessorCommand {
    Request {
        request: Box<ClientRequest>,
        trace: Option<codex_protocol::protocol::W3cTraceContext>,
    },
    Notification(ClientNotification),
}

pub(super) async fn start_uninitialized(
    args: InProcessStartArgs,
) -> IoResult<InProcessClientHandle> {
    let channel_capacity = args.channel_capacity.max(1);
    let reserved_capacity = channel_capacity.checked_add(CONTROL_REQUEST_CAPACITY)
        .filter(|&capacity| capacity <= tokio::sync::Semaphore::MAX_PERMITS)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput,
            "channel_capacity plus control reserve exceeds Tokio's permit limit"))?;
    let installation_id = resolve_installation_id(&args.config.codex_home).await?;
    // Shutdown can run before the spawned message processor is ready.
    let _ = codex_protocol::timing::observations::prepare_runtime_async_lane();
    let (client_tx, mut client_rx) = ControlReserveSender::<InProcessClientMessage>::channel(
        reserved_capacity,
    );
    let (event_tx, event_rx) = mpsc::channel::<InProcessServerEvent>(channel_capacity);

    let runtime_handle = tokio::spawn(async move {
        let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<OutgoingEnvelope>(channel_capacity);
        let (notification_tx, mut notification_rx) =
            mpsc::channel::<OutgoingEnvelope>(channel_capacity);
        let auth_manager = AuthManager::shared_from_config(args.config.as_ref()).await;
        let analytics_events_client =
            analytics_events_client_from_config(Arc::clone(&auth_manager), args.config.as_ref());
        let outgoing_message_sender = Arc::new(
            OutgoingMessageSender::new(outgoing_tx, analytics_events_client.clone())
                .with_notification_sender(notification_tx),
        );

        let (writer_tx, mut writer_rx) = mpsc::channel::<QueuedOutgoingMessage>(channel_capacity);
        let outbound_initialized = Arc::new(AtomicBool::new(false));
        let delivery_failure = tokio_util::sync::CancellationToken::new();
        let outbound_experimental_api_enabled = Arc::new(AtomicBool::new(false));
        outgoing_message_sender
            .connection_opened_with_runtime(
                IN_PROCESS_CONNECTION_ID,
                codex_app_server_transport::ConnectionOrigin::InProcess,
                Arc::clone(&outbound_initialized),
                delivery_failure.clone(),
            )
            .await;
        let outbound_opted_out_notification_methods = Arc::new(
            crate::transport::OutboundNotificationOptOuts::new(HashSet::new()),
        );

        // Transcript backpressure belongs to this single ordered owner. Responses,
        // interrupts and client replies continue through the independent runtime loop.
        let mut notification_handle = tokio::spawn({
            let event_tx = event_tx.clone();
            let delivery_failure = delivery_failure.clone();
            let initialized = Arc::clone(&outbound_initialized);
            let experimental = Arc::clone(&outbound_experimental_api_enabled);
            let opt_outs = Arc::clone(&outbound_opted_out_notification_methods);
            async move {
                let _delivery_owner = delivery_failure.clone().drop_guard();
                let (tx, mut rx) = mpsc::channel(1);
                let mut connections = HashMap::from([(
                    IN_PROCESS_CONNECTION_ID,
                    OutboundConnectionState::new(
                        tx,
                        initialized,
                        experimental,
                        opt_outs,
                        // This owner drains the single-slot writer immediately below.
                        // Do not select deferred physical-stdio delivery: it can enqueue
                        // after try_recv, stranding the last event without another wakeup.
                        Some(delivery_failure.clone()),
                        delivery_failure.clone(),
                    )
                    .with_in_process_delivery(),
                )]);
                let mut delivery_tasks = tokio::task::JoinSet::new();
                let mut skipped = 0;
                loop {
                    let envelope = tokio::select! {
                        _ = delivery_failure.cancelled() => break,
                        envelope = notification_rx.recv() => match envelope { Some(envelope) => envelope, None => break },
                    };
                    route_outgoing_envelope(&mut connections, envelope, &mut delivery_tasks).await;
                    // Filtering can intentionally omit a notification.
                    let Ok(queued) = rx.try_recv() else { continue };
                    let delivery = if let OutgoingMessage::AppServerNotification(notification) =
                        queued.message
                    {
                        tokio::select! {
                            _ = delivery_failure.cancelled() => NotificationDelivery::Closed,
                            delivered = forward_server_notification(&event_tx, &mut skipped, notification) => delivered,
                        }
                    } else {
                        NotificationDelivery::Delivered
                    };
                    if delivery == NotificationDelivery::Closed {
                        delivery_failure.cancel();
                        break;
                    }
                    if delivery == NotificationDelivery::Delivered
                        && let Some(ack) = queued.write_complete_tx
                    {
                        let _ = ack.send(std::time::Instant::now());
                    }
                }
            }
        });

        let mut outbound_connections = HashMap::<ConnectionId, OutboundConnectionState>::new();
        outbound_connections.insert(
            IN_PROCESS_CONNECTION_ID,
            OutboundConnectionState::new(
                writer_tx,
                Arc::clone(&outbound_initialized),
                Arc::clone(&outbound_experimental_api_enabled),
                Arc::clone(&outbound_opted_out_notification_methods),
                Some(delivery_failure.clone()),
                delivery_failure.clone(),
            )
            .with_in_process_delivery(),
        );
        let outbound_shutdown = delivery_failure.clone();
        let mut outbound_handle = tokio::spawn(async move {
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
        });

        let processor_outgoing = Arc::clone(&outgoing_message_sender);
        let config_manager = ConfigManager::new(
            args.config.codex_home.to_path_buf(),
            args.cli_overrides,
            args.loader_overrides,
            args.strict_config,
            args.cloud_config_bundle,
            args.arg0_paths.clone(),
            args.thread_config_loader,
        );
        let requirements_shutdown = delivery_failure.child_token();
        let _requirements_lifetime = requirements_shutdown.clone().drop_guard();
        let mut requirements_handle = tokio::spawn(
            config_manager
                .clone()
                .recheck_requirements_after_identity_completion(
                    Arc::clone(&auth_manager),
                    args.config.chatgpt_base_url.clone(),
                    args.config.http_client_factory(),
                    requirements_shutdown,
                ),
        );
        let (processor_tx, mut processor_rx) = ControlReserveSender::<ProcessorCommand>::channel(
            reserved_capacity,
        );
        let processor_shutdown = tokio_util::sync::CancellationToken::new();
        let stop_processor = processor_shutdown.clone();
        let processor_lifetime = delivery_failure.clone().drop_guard();
        let mut processor_handle = tokio::spawn(async move {
            let _worker_owner = processor_lifetime;
            let processor_args = MessageProcessorArgs {
                outgoing: Arc::clone(&processor_outgoing),
                analytics_events_client,
                arg0_paths: args.arg0_paths,
                config: args.config,
                config_manager,
                environment_manager: args.environment_manager,
                feedback: args.feedback,
                log_db: args.log_db,
                state_db: args.state_db,
                config_warnings: args.config_warnings,
                session_source: args.session_source,
                auth_manager,
                installation_id,
                rpc_transport: AppServerRpcTransport::InProcess,
                remote_control_handle: None,
                plugin_startup_tasks: crate::PluginStartupTasks::Start,
            };
            let processor = tokio::task::spawn_blocking(move || {
                Arc::new(MessageProcessor::new(processor_args))
            })
            .await
            .unwrap_or_else(|error| {
                panic!("embedded message processor construction failed: {error:?}")
            });
            let mut thread_created_rx = processor.subscribe_thread_created();
            let session = Arc::new(ConnectionSessionState::new());
            let mut listen_for_threads = true;
            let mut thread_attachment_tasks = tokio::task::JoinSet::new();

            loop {
                tokio::select! {
                    biased;
                    _ = stop_processor.cancelled() => break,
                    command = processor_rx.recv() => {
                        match command {
                            Some(ProcessorCommand::Request { request, trace }) => {
                                let was_initialized = session.initialized();
                                processor
                                    .process_client_request(
                                        IN_PROCESS_CONNECTION_ID,
                                        *request,
                                        Arc::clone(&session),
                                        &outbound_initialized,
                                        trace,
                                    )
                                    .await;
                                let is_initialized = session.initialized();
                                if !was_initialized && is_initialized {
                                    let opted_out_notification_methods_snapshot =
                                        session.opted_out_notification_methods();
                                    let experimental_api_enabled =
                                        session.experimental_api_enabled();

                                    if !outbound_opted_out_notification_methods
                                        .replace(opted_out_notification_methods_snapshot)
                                    {
                                        warn!(target: TRACE_TARGET, "failed to update outbound opted-out notifications");
                                    }
                                    outbound_experimental_api_enabled.store(
                                        experimental_api_enabled,
                                        Ordering::Release,
                                    );

                                    processor.send_initialize_notifications()
                                        .await;
                                }
                            }
                            Some(ProcessorCommand::Notification(notification)) => {
                                processor.process_client_notification(notification).await;
                            }
                            None => {
                                break;
                            }
                        }
                    }
                    result = thread_attachment_tasks.join_next(), if !thread_attachment_tasks.is_empty() => {
                        match result {
                            Some(Ok(keep_listening)) => listen_for_threads = keep_listening,
                            Some(Err(error)) => warn!(target: TRACE_TARGET, %error, "thread listener attachment worker failed"),
                            None => {}
                        }
                    }
                    created = thread_created_rx.recv(), if listen_for_threads && thread_attachment_tasks.is_empty() => {
                        let connection_ids = if session.initialized() {
                            vec![IN_PROCESS_CONNECTION_ID]
                        } else {
                            Vec::<ConnectionId>::new()
                        };
                        let processor = Arc::clone(&processor);
                        thread_attachment_tasks.spawn(async move {
                            processor.handle_thread_created_event(created, connection_ids).await
                        });
                    }
                }
            }

            processor.clear_runtime_references().await;
            thread_attachment_tasks.shutdown().await;
            processor.cancel_active_login().await;
            processor
                .connection_closed(IN_PROCESS_CONNECTION_ID, &session)
                .await;
            processor.clear_all_listeners().await;
            processor.drain_background_tasks().await;
            let result = processor.shutdown_threads_with_result().await;
            processor.wait_for_background_tasks().await;
            processor.finish_shutdown_delivery().await;
            result
        });
        let mut pending_request_responses =
            HashMap::<RequestId, oneshot::Sender<PendingClientRequestResponse>>::new();
        let mut pending_controls = HashSet::new();
        let mut shutdown_ack = None;
        let mut skipped_events = 0usize;
        let mut notification_result = None;
        let mut outbound_result = None;
        let mut processor_result = None;

        loop {
            if delivery_failure.is_cancelled() {
                break;
            }
            tokio::select! {
                _ = delivery_failure.cancelled() => break,
                result = &mut notification_handle => { notification_result = Some(result); break; }
                result = &mut outbound_handle => { outbound_result = Some(result); break; }
                result = &mut processor_handle => { processor_result = Some(result); break; }
                message = client_rx.recv() => {
                    match message {
                        Some(InProcessClientMessage::Request { request, trace, response_tx }) => {
                            let request = *request;
                            let request_id = request.id().clone();
                            let control = in_process_request_is_control(&request);
                            let at_capacity = if control {
                                pending_controls.len() >= CONTROL_REQUEST_CAPACITY
                            } else {
                                pending_request_responses.len().saturating_sub(pending_controls.len()) >= channel_capacity
                            };
                            match pending_request_responses.entry(request_id.clone()) {
                                Entry::Vacant(entry) => {
                                    // Cancellation of a waiter does not cancel dispatched work;
                                    // retain its ID and capacity until the real reply arrives.
                                    if at_capacity {
                                        let _ = response_tx.send(Err(overloaded_error(
                                            OverloadReason::InFlightTaskCapacity,
                                            "in-process app-server in-flight request capacity reached",
                                        )));
                                        continue;
                                    }
                                    entry.insert(response_tx);
                                    if control { pending_controls.insert(request_id.clone()); }
                                }
                                Entry::Occupied(_) => {
                                    let _ = response_tx.send(Err(invalid_request(format!(
                                        "duplicate request id: {request_id:?}"
                                    ))));
                                    continue;
                                }
                            }

                            match processor_tx.try_send_with_control_reserve(
                                ProcessorCommand::Request { request: Box::new(request), trace },
                                control,
                                CONTROL_REQUEST_CAPACITY,
                            ) {
                                Ok(()) => {}
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    pending_controls.remove(&request_id);
                                    if let Some(response_tx) =
                                        pending_request_responses.remove(&request_id)
                                    {
                                        let _ = response_tx.send(Err(overloaded_error(
                                            OverloadReason::InProcessRequestQueue,
                                            "in-process app-server request queue is full",
                                        )));
                                    }
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    pending_controls.remove(&request_id);
                                    if let Some(response_tx) =
                                        pending_request_responses.remove(&request_id)
                                    {
                                        let _ = response_tx.send(Err(internal_error(
                                            "in-process app-server request processor is closed",
                                        )));
                                    }
                                    break;
                                }
                            }
                        }
                        Some(InProcessClientMessage::Notification { notification }) => {
                            match processor_tx.try_send_with_control_reserve(
                                ProcessorCommand::Notification(notification),
                                false,
                                CONTROL_REQUEST_CAPACITY,
                            ) {
                                Ok(()) => {}
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    warn!(target: TRACE_TARGET, "dropping in-process client notification (queue full)");
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    break;
                                }
                            }
                        }
                        Some(InProcessClientMessage::ServerRequestResponse { request_id, result }) => {
                            outgoing_message_sender
                                .notify_client_response(IN_PROCESS_CONNECTION_ID, request_id, result)
                                .await;
                        }
                        Some(InProcessClientMessage::ServerRequestError { request_id, error }) => {
                            outgoing_message_sender
                                .notify_client_error(IN_PROCESS_CONNECTION_ID, request_id, error)
                                .await;
                        }
                        Some(InProcessClientMessage::Shutdown { done_tx }) => {
                            shutdown_ack = Some(done_tx);
                            break;
                        }
                        None => {
                            break;
                        }
                    }
                }
                queued_message = writer_rx.recv() => {
                    let Some(queued_message) = queued_message else {
                        break;
                    };
                    let outgoing_message = queued_message.message;
                    let mut delivered = true;
                    match outgoing_message {
                        OutgoingMessage::Response(response) => {
                            pending_controls.remove(&response.id);
                            if let Some(response_tx) = pending_request_responses.remove(&response.id) {
                                // Matching the request route settles publication even
                                // when the caller dropped its waiter after dispatch.
                                let _ = response_tx.send(Ok(response.result));
                            } else {
                                delivered = false;
                                warn!(
                                    target: TRACE_TARGET,
                                    request_id = ?response.id,
                                    "dropping unmatched in-process response"
                                );
                            }
                        }
                        OutgoingMessage::Error(error) => {
                            pending_controls.remove(&error.id);
                            if let Some(response_tx) = pending_request_responses.remove(&error.id) {
                                let _ = response_tx.send(Err(error.error));
                            } else {
                                warn!(
                                    target: TRACE_TARGET,
                                    request_id = ?error.id,
                                    "dropping unmatched in-process error response"
                                );
                            }
                        }
                        OutgoingMessage::Request(request) => {
                            if let Err(delivery_error) =
                                forward_server_request(&event_tx, &mut skipped_events, request)
                            {
                                let (error, request) = match delivery_error {
                                    ServerRequestDeliveryError::Full(request) => (
                                        overloaded_error(
                                            OverloadReason::InProcessServerRequestQueue,
                                            "in-process server request queue is full",
                                        ),
                                        request,
                                    ),
                                    ServerRequestDeliveryError::Closed(request) => (
                                        internal_error(
                                            "in-process server request consumer is closed",
                                        ),
                                        request,
                                    ),
                                };
                                let request_id = request.id().clone();
                                outgoing_message_sender
                                    .notify_client_error(
                                        IN_PROCESS_CONNECTION_ID,
                                        request_id,
                                        error,
                                    )
                                    .await;
                            }
                        }
                        OutgoingMessage::AppServerNotification(notification) => {
                            let delivery = tokio::select! {
                                _ = delivery_failure.cancelled() => NotificationDelivery::Closed,
                                delivered = forward_server_notification(
                                    &event_tx,
                                    &mut skipped_events,
                                    notification,
                                ) => delivered,
                            };
                            if delivery == NotificationDelivery::Closed {
                                break;
                            }
                            delivered = delivery == NotificationDelivery::Delivered;
                        }
                    }
                    if delivered && let Some(write_complete_tx) = queued_message.write_complete_tx {
                        let _ = write_complete_tx.send(std::time::Instant::now());
                    }
                }
            }
        }

        // Stop not-yet-started commands before settling their callers. An
        // already-entered handler keeps its owner through committed cleanup.
        processor_shutdown.cancel();
        delivery_failure.cancel();
        let cleanup_deadline = tokio::time::Instant::now() + SHUTDOWN_TIMEOUT;
        let notification_result = finish_in_process_task(
            "notification",
            &mut notification_handle,
            notification_result,
            cleanup_deadline,
        )
        .await;
        // Settle requests queued while lossless event delivery was blocked.
        drop(client_rx);
        drop(writer_rx);
        drop(processor_tx);
        outgoing_message_sender
            .cancel_all_requests(Some(internal_error(
                "in-process app-server runtime is shutting down",
            )))
            .await;
        // Drop the runtime's last sender before awaiting the router task so
        // `outgoing_rx.recv()` can observe channel closure and exit cleanly.
        drop(outgoing_message_sender);
        for (_, response_tx) in pending_request_responses {
            let _ = response_tx.send(Err(internal_error(
                "in-process app-server runtime is shutting down",
            )));
        }

        let processor_result = finish_in_process_task(
            "processor",
            &mut processor_handle,
            processor_result,
            cleanup_deadline,
        )
        .await
        .and_then(|result| result);
        let outbound_result = finish_in_process_task(
            "outbound",
            &mut outbound_handle,
            outbound_result,
            cleanup_deadline,
        )
        .await;
        let requirements_result = finish_in_process_task(
            "requirements",
            &mut requirements_handle,
            None,
            cleanup_deadline,
        )
        .await;
        for (owner, result) in [
            ("notification", &notification_result),
            ("processor", &processor_result),
            ("outbound", &outbound_result),
            ("requirements", &requirements_result),
        ] {
            if let Err(error) = result {
                warn!(target: TRACE_TARGET, owner, %error, "in-process worker shutdown failed");
            }
        }
        // Cleanup all peers before returning the first failure.
        let shutdown_result = notification_result
            .and(processor_result)
            .and(outbound_result)
            .and(requirements_result);

        if let Some(done_tx) = shutdown_ack {
            let _ = done_tx.send(
                shutdown_result
                    .as_ref()
                    .map(|_| ())
                    .map_err(|error| IoError::new(error.kind(), error.to_string())),
            );
        }
        shutdown_result
    });

    Ok(InProcessClientHandle {
        observation_id: codex_protocol::timing::client_probe::instance(),
        client: InProcessClientSender { client_tx },
        event_rx,
        runtime_handle,
        initialize_response: None,
    })
}
