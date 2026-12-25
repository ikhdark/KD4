//! Owns running the message processor for an embedded client.

use std::sync::Arc;

use super::IN_PROCESS_CONNECTION_ID;
use super::TRACE_TARGET;
use super::negotiated_output::NegotiatedOutput;
use crate::outgoing_message::ConnectionId;
use codex_app_server_handlers::MessageProcessor;
use codex_app_server_handlers::MessageProcessorArgs;
use codex_app_server_protocol_types::ClientNotification;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_rpc::connection_session::ConnectionSessionState;
use std::io::Result as IoResult;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

pub(super) enum ProcessorCommand {
    Request {
        request: Box<ClientRequest>,
        trace: Option<codex_protocol::protocol::W3cTraceContext>,
    },
    Notification(ClientNotification),
}

/// Serves commands until `stop_processor` fires, then drains every thread it started.
pub(super) async fn run_processor(
    processor_args: MessageProcessorArgs,
    processor_rx: &mut mpsc::Receiver<ProcessorCommand>,
    stop_processor: &CancellationToken,
    outbound: &NegotiatedOutput,
) -> IoResult<()> {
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
                                &outbound.initialized,
                                trace,
                            )
                            .await;
                        let is_initialized = session.initialized();
                        if !was_initialized && is_initialized {
                            outbound.adopt(&session);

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
}
