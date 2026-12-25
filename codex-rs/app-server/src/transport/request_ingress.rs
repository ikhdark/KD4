//! Owns how many requests one connection may queue.

use std::sync::Arc;

use codex_app_server_protocol_types::JSONRPCRequest;
use codex_app_server_transport::MAX_CONTROL_REQUEST_BYTES;
use tokio::sync::mpsc;

pub(crate) struct QueuedConnectionRequest {
    pub(crate) request: JSONRPCRequest,
    pub(crate) _credit: tokio::sync::OwnedSemaphorePermit,
}

pub(crate) struct ConnectionRequestIngress {
    sender: mpsc::Sender<QueuedConnectionRequest>,
    bytes: Arc<tokio::sync::Semaphore>,
    control_bytes: Arc<tokio::sync::Semaphore>,
}

const CONNECTION_REQUEST_CAPACITY: usize = 64;

const CONNECTION_CONTROL_CAPACITY: usize = 8;

const CONNECTION_REQUEST_BYTES: usize = 16 * 1024 * 1024;

impl ConnectionRequestIngress {
    pub(crate) fn channel() -> (Self, mpsc::Receiver<QueuedConnectionRequest>) {
        let (sender, receiver) =
            mpsc::channel(CONNECTION_REQUEST_CAPACITY + CONNECTION_CONTROL_CAPACITY);
        (Self {
            sender,
            bytes: Arc::new(tokio::sync::Semaphore::new(CONNECTION_REQUEST_BYTES)),
            control_bytes: Arc::new(tokio::sync::Semaphore::new(
                CONNECTION_CONTROL_CAPACITY * MAX_CONTROL_REQUEST_BYTES,
            )),
        }, receiver)
    }

    pub(crate) fn try_send(
        &self,
        request: JSONRPCRequest,
    ) -> Result<(), mpsc::error::TrySendError<JSONRPCRequest>> {
        // Reserve a slot before sizing a payload that may already be rejected.
        let slot = match self.sender.try_reserve() {
            Ok(slot) => slot,
            Err(mpsc::error::TrySendError::Full(())) =>
                return Err(mpsc::error::TrySendError::Full(request)),
            Err(mpsc::error::TrySendError::Closed(())) =>
                return Err(mpsc::error::TrySendError::Closed(request)),
        };
        let control_bytes = codex_app_server_protocol_types::client_request_is_control(&request.method)
            .then(|| codex_app_server_transport::serialized_request_bytes_up_to(
                &request, MAX_CONTROL_REQUEST_BYTES,
            ));
        let control = control_bytes.is_some_and(|bytes| bytes <= MAX_CONTROL_REQUEST_BYTES);
        if !control && self.sender.capacity() < CONNECTION_CONTROL_CAPACITY {
            return Err(mpsc::error::TrySendError::Full(request));
        }
        let (bytes, budget) = if control {
            (control_bytes.unwrap_or(MAX_CONTROL_REQUEST_BYTES), &self.control_bytes)
        } else {
            (codex_app_server_transport::serialized_request_bytes_up_to(
                &request, CONNECTION_REQUEST_BYTES,
            ), &self.bytes)
        };
        let limit = if control {
            MAX_CONTROL_REQUEST_BYTES
        } else {
            CONNECTION_REQUEST_BYTES
        };
        if bytes > limit {
            return Err(mpsc::error::TrySendError::Full(request));
        }
        let Ok(credit) = Arc::clone(budget).try_acquire_many_owned(bytes.max(1) as u32) else {
            return Err(mpsc::error::TrySendError::Full(request));
        };
        slot.send(QueuedConnectionRequest { request, _credit: credit });
        Ok(())
    }
}
