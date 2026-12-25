//! Owns starting the embedded server and the loop that joins its lanes.

use std::io::Result as IoResult;
use std::ops::ControlFlow;
use std::sync::Arc;

use super::CONTROL_REQUEST_CAPACITY;
use super::IN_PROCESS_CONNECTION_ID;
use super::InProcessClientHandle;
use super::InProcessClientMessage;
use super::InProcessClientSender;
use super::InProcessStartArgs;
use super::negotiated_output::NegotiatedOutput;
use super::notification_relay::spawn_notification_relay;
use super::pending_requests::PendingRequests;
use super::processor::ProcessorCommand;
use super::processor::run_processor;
use super::queued_event::QueuedEvent;
use super::response_lane::spawn_response_lane;
use super::shutdown::ShutdownAck;
use crate::analytics::analytics_events_client_from_config;
use crate::config_manager::ConfigManager;
use crate::outgoing_message::OutgoingEnvelope;
use crate::outgoing_message::OutgoingMessageSender;
use crate::outgoing_message::QueuedOutgoingMessage;
use codex_analytics::AppServerRpcTransport;
use codex_app_server_handlers::MessageProcessorArgs;
use codex_app_server_transport::ControlReserveSender;
use codex_core::resolve_installation_id;
use codex_login::AuthManager;
use tokio::sync::mpsc;
use tokio::task::JoinError;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// The workers of one embedded server. A result is set when its worker ended the loop.
pub(super) struct RuntimeTasks {
    pub(super) notification: JoinHandle<()>,
    pub(super) notification_result: Option<Result<(), JoinError>>,
    pub(super) outbound: JoinHandle<()>,
    pub(super) outbound_result: Option<Result<(), JoinError>>,
    pub(super) processor: JoinHandle<IoResult<()>>,
    pub(super) processor_result: Option<Result<IoResult<()>, JoinError>>,
    pub(super) requirements: JoinHandle<()>,
}

/// What the lanes share while the embedded server runs.
pub(super) struct EmbeddedRuntime {
    pub(super) client_rx: mpsc::Receiver<InProcessClientMessage>,
    pub(super) writer_rx: mpsc::Receiver<QueuedOutgoingMessage>,
    pub(super) event_tx: mpsc::Sender<QueuedEvent>,
    pub(super) skipped_events: usize,
    pub(super) processor_tx: ControlReserveSender<ProcessorCommand>,
    pub(super) processor_shutdown: CancellationToken,
    pub(super) outgoing_message_sender: Arc<OutgoingMessageSender>,
    pub(super) delivery_failure: CancellationToken,
    pub(super) pending: PendingRequests,
    pub(super) channel_capacity: usize,
    pub(super) tasks: RuntimeTasks,
}

impl EmbeddedRuntime {
    /// Runs until the client, a worker or a delivery failure ends the server.
    async fn serve(&mut self) -> ShutdownAck {
        loop {
            if self.delivery_failure.is_cancelled() {
                return None;
            }
            tokio::select! {
                _ = self.delivery_failure.cancelled() => return None,
                // A retained sender cannot keep an input-capable runtime alive
                // after its only event consumer has gone away.
                _ = self.event_tx.closed() => return self.finish_client_messages().await,
                result = &mut self.tasks.notification => { self.tasks.notification_result = Some(result); return None; }
                result = &mut self.tasks.outbound => { self.tasks.outbound_result = Some(result); return None; }
                result = &mut self.tasks.processor => { self.tasks.processor_result = Some(result); return None; }
                message = self.client_rx.recv() => {
                    if let ControlFlow::Break(shutdown_ack) = self.accept_client_message(message).await {
                        return shutdown_ack;
                    }
                }
                queued_message = self.writer_rx.recv() => {
                    let queued_message = queued_message?;
                    if self.deliver_to_client(queued_message).await.is_break() {
                        return None;
                    }
                }
            }
        }
    }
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
    let (client_tx, client_rx) = ControlReserveSender::<InProcessClientMessage>::channel(
        reserved_capacity,
    );
    let (event_tx, event_rx) = mpsc::channel::<QueuedEvent>(channel_capacity);

    let runtime_handle = tokio::spawn(async move {
        let (outgoing_tx, outgoing_rx) = mpsc::channel::<OutgoingEnvelope>(channel_capacity);
        let (notification_tx, notification_rx) =
            mpsc::channel::<OutgoingEnvelope>(channel_capacity);
        let auth_manager = AuthManager::shared_from_config(args.config.as_ref()).await;
        let analytics_events_client =
            analytics_events_client_from_config(Arc::clone(&auth_manager), args.config.as_ref());
        let outgoing_message_sender = Arc::new(
            OutgoingMessageSender::new(outgoing_tx, analytics_events_client.clone())
                .with_notification_sender(notification_tx),
        );

        let (writer_tx, writer_rx) = mpsc::channel::<QueuedOutgoingMessage>(channel_capacity);
        let outbound = NegotiatedOutput::new();
        let delivery_failure = CancellationToken::new();
        outgoing_message_sender
            .connection_opened_with_runtime(
                IN_PROCESS_CONNECTION_ID,
                codex_app_server_transport::ConnectionOrigin::InProcess,
                Arc::clone(&outbound.initialized),
                delivery_failure.clone(),
            )
            .await;

        let notification_handle = spawn_notification_relay(
            event_tx.clone(),
            notification_rx,
            delivery_failure.clone(),
            outbound.clone(),
        );
        let outbound_handle =
            spawn_response_lane(outgoing_rx, writer_tx, &delivery_failure, &outbound);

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
        let requirements_handle = tokio::spawn(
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
        let processor_shutdown = CancellationToken::new();
        let stop_processor = processor_shutdown.clone();
        let processor_lifetime = delivery_failure.clone().drop_guard();
        let processor_handle = tokio::spawn(async move {
            let _worker_owner = processor_lifetime;
            let processor_args = MessageProcessorArgs {
                outgoing: Arc::clone(&processor_outgoing),
                analytics_events_client,
                arg0_paths: args.arg0_paths,
                config: args.config,
                config_manager,
                environment_manager: args.environment_manager,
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
            run_processor(processor_args, &mut processor_rx, &stop_processor, &outbound).await
        });

        let mut runtime = EmbeddedRuntime {
            client_rx,
            writer_rx,
            event_tx,
            skipped_events: 0,
            processor_tx,
            processor_shutdown,
            outgoing_message_sender,
            delivery_failure,
            pending: PendingRequests::default(),
            channel_capacity,
            tasks: RuntimeTasks {
                notification: notification_handle,
                notification_result: None,
                outbound: outbound_handle,
                outbound_result: None,
                processor: processor_handle,
                processor_result: None,
                requirements: requirements_handle,
            },
        };
        let shutdown_ack = runtime.serve().await;
        runtime.finish(shutdown_ack).await
    });

    Ok(InProcessClientHandle {
        observation_id: codex_protocol::timing::observations::next_instance(),
        client: InProcessClientSender { client_tx },
        event_rx,
        runtime_handle,
        initialize_response: None,
    })
}
