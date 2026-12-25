//! Owns when a server attaches its clients to newly created threads.

use std::sync::Arc;

use codex_app_server_handlers::MessageProcessor;
use codex_protocol::ThreadId;
use tokio::sync::broadcast;
use tokio::task::JoinError;
use tokio::task::JoinSet;

use crate::outgoing_message::ConnectionId;

pub(crate) const ATTACHMENT_WORKER_FAILED: &str = "thread listener attachment worker failed";

/// One ordered lifecycle worker; the bounded broadcast coalesces overflow into
/// the existing lag/resync path instead of blocking ingress.
pub(crate) struct ThreadAttachments {
    created_rx: broadcast::Receiver<ThreadId>,
    worker: JoinSet<bool>,
    listening: bool,
}

pub(crate) enum ThreadAttachmentEvent {
    /// Answer with [`ThreadAttachments::attach`].
    Created(Result<ThreadId, broadcast::error::RecvError>),
    WorkerFailed(JoinError),
}

impl ThreadAttachments {
    pub(crate) fn new(processor: &MessageProcessor) -> Self {
        Self {
            created_rx: processor.subscribe_thread_created(),
            worker: JoinSet::new(),
            listening: true,
        }
    }

    /// Waits for the running worker before it takes another creation. Pends
    /// forever once the broadcast has closed. Safe to cancel.
    pub(crate) async fn next(&mut self) -> ThreadAttachmentEvent {
        while let Some(result) = self.worker.join_next().await {
            match result {
                Ok(keep_listening) => self.listening = keep_listening,
                Err(error) => return ThreadAttachmentEvent::WorkerFailed(error),
            }
        }
        if !self.listening {
            return std::future::pending().await;
        }
        ThreadAttachmentEvent::Created(self.created_rx.recv().await)
    }

    pub(crate) fn attach(
        &mut self,
        processor: &Arc<MessageProcessor>,
        created: Result<ThreadId, broadcast::error::RecvError>,
        connection_ids: Vec<ConnectionId>,
    ) {
        let processor = Arc::clone(processor);
        self.worker.spawn(async move {
            processor.handle_thread_created_event(created, connection_ids).await
        });
    }

    pub(crate) async fn shutdown(&mut self) {
        self.worker.shutdown().await;
    }
}