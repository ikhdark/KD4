//! Shared admission and native control lane. The endpoint owns its RPC reply
//! and keeps its session reservation until terminal delivery.
use std::sync::Arc;

use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_rpc::error_code::internal_error;
use codex_utils_pty::{ProcessHandle, TerminalSize};
use tokio::sync::{mpsc, oneshot};

use crate::native_process::{handle_process_resize, request_terminate_off_runtime};
use crate::stdin::{StdinQueue, StdinWriteRequest};

#[derive(Clone)]
pub(crate) struct ProcessControls {
    tx: mpsc::Sender<ControlRequest>,
    pub(crate) stdin: StdinQueue,
}

pub(crate) enum Control {
    Resize { size: TerminalSize },
    Terminate,
}

pub(crate) struct ControlRequest {
    control: Control,
    response_tx: Option<oneshot::Sender<Result<(), JSONRPCErrorError>>>,
}

impl ProcessControls {
    pub(crate) fn channels(tty: bool) -> (
        Self,
        mpsc::Receiver<ControlRequest>,
        mpsc::Receiver<StdinWriteRequest>,
    ) {
        let (tx, controls) = mpsc::channel(32);
        // Dedicated FIFO writer: a slow child cannot block kill, resize or exit.
        let (stdin, writes) = StdinQueue::channel(tty);
        (Self { tx, stdin }, controls, writes)
    }

    pub(crate) async fn disconnect(self) {
        let _ = self.tx.send(ControlRequest {
            control: Control::Terminate,
            response_tx: None,
        }).await;
    }

    pub(crate) async fn send(
        self,
        control: Control,
        closed: impl Fn() -> JSONRPCErrorError,
    ) -> Result<(), JSONRPCErrorError> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(ControlRequest { control, response_tx: Some(tx) })
            .await.map_err(|_| closed())?;
        rx.await.map_err(|_| closed())?
    }
}

impl ControlRequest {
    /// A dropped receiver is diagnostic only, never a reason to repeat the control.
    pub(crate) async fn execute(self, session: &Arc<ProcessHandle>) -> bool {
        let result = match self.control {
            Control::Resize { size } => handle_process_resize(session, size).await,
            Control::Terminate => request_terminate_off_runtime(session)
                .await.map_err(|error| internal_error(error.to_string())),
        };
        self.response_tx.is_none_or(|tx| tx.send(result).is_ok())
    }
}
