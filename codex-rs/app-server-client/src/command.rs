//! Bounded facade commands shared by the embedded and remote workers.

use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::Result as IoResult;

use codex_app_server_protocol_types::ClientNotification;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::Result as JsonRpcResult;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::RequestResult;

pub(super) const CONTROL_REQUEST_CAPACITY: usize = 8;
pub(super) type ResponseSender = oneshot::Sender<IoResult<RequestResult>>;

/// These commands await an acknowledgement, not a server RPC response.
pub(super) enum ClientAction {
    Notify(ClientNotification),
    Resolve { request_id: RequestId, result: JsonRpcResult },
    Reject { request_id: RequestId, error: JSONRPCErrorError },
}

/// Each transport owns its prepared request and shutdown receipt types.
pub(super) enum ClientCommand<R, S> {
    Request {
        request: R,
        response_tx: ResponseSender,
    },
    Action {
        action: ClientAction,
        response_tx: oneshot::Sender<IoResult<()>>,
    },
    Shutdown {
        response_tx: oneshot::Sender<S>,
    },
}

impl<R, S> ClientCommand<R, S> {
    /// Only skip requests whose waiter disappeared before dispatch. Dropping a
    /// waiter cannot retract an action, shutdown, or already dispatched RPC.
    pub(super) fn is_abandoned_request(&self) -> bool {
        matches!(
            self,
            Self::Request { response_tx, .. } if response_tx.is_closed()
        )
    }
}

pub(super) struct CommandSender<C> {
    tx: mpsc::Sender<C>,
    transport: &'static str,
}

impl<C> Clone for CommandSender<C> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            transport: self.transport,
        }
    }
}

impl<R, S> CommandSender<ClientCommand<R, S>> {
    pub(super) fn channel(
        transport: &'static str,
        capacity: usize,
    ) -> (Self, mpsc::Receiver<ClientCommand<R, S>>) {
        let (tx, rx) = mpsc::channel(capacity);
        (Self { tx, transport }, rx)
    }

    async fn send<T>(
        &self,
        operation: &'static str,
        command: impl FnOnce(oneshot::Sender<IoResult<T>>) -> ClientCommand<R, S>,
    ) -> IoResult<T> {
        let closed = |channel: &str| {
            IoError::new(
                ErrorKind::BrokenPipe,
                format!("{} app-server {channel} channel is closed", self.transport),
            )
        };
        let (response_tx, response_rx) = oneshot::channel();
        self.tx.send(command(response_tx)).await.map_err(|_| closed("worker"))?;
        response_rx.await.map_err(|_| closed(operation))?
    }

    pub(super) async fn request(&self, request: R) -> IoResult<RequestResult> {
        self.send("request", |response_tx| ClientCommand::Request {
            request,
            response_tx,
        })
        .await
    }

    pub(super) async fn action(&self, action: ClientAction) -> IoResult<()> {
        let operation = match &action {
            ClientAction::Notify(_) => "notify",
            ClientAction::Resolve { .. } => "resolve",
            ClientAction::Reject { .. } => "reject",
        };
        self.send(operation, |response_tx| ClientCommand::Action {
            action,
            response_tx,
        })
        .await
    }

    /// The shutdown owner must still join its worker if admission fails.
    pub(super) async fn send_shutdown(&self, response_tx: oneshot::Sender<S>) -> bool {
        self.tx.send(ClientCommand::Shutdown { response_tx }).await.is_ok()
    }
}
