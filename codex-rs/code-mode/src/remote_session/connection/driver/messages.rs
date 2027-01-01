//! The driver owns pending replies after admission. Dropping a caller cancels
//! its interest but does not prove that an execute request never ran.

use std::sync::Arc;

use codex_code_mode_protocol::CancellationCause;
use codex_code_mode_protocol::CellId;
use codex_code_mode_protocol::CellStartError;
use codex_code_mode_protocol::CodeModeSessionDelegate;
use codex_code_mode_protocol::ExecuteRequest;
use codex_code_mode_protocol::RuntimeResponse;
use codex_code_mode_protocol::StartedCell;
use codex_code_mode_protocol::WaitOutcome;
use codex_code_mode_protocol::WaitRequest;
use codex_code_mode_protocol::host::DelegateRequestId;
use codex_code_mode_protocol::host::DelegateResponse;
use codex_code_mode_protocol::host::HostRequestError;
use codex_code_mode_protocol::host::HostToClient;
use codex_code_mode_protocol::host::RequestId;
use codex_code_mode_protocol::host::RequestKind;
use codex_code_mode_protocol::host::SessionId;
use codex_code_mode_protocol::host::WireCellId;
use codex_code_mode_protocol::host::WireWaitRequest;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::cleanup::SessionCleanup;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::remote_session) struct RemoteSession {
    pub(in crate::remote_session) id: SessionId,
    pub(in crate::remote_session) generation: u64,
}

pub(in crate::remote_session::connection) enum DriverCommand {
    OpenSession {
        session: RemoteSession,
        delegate: Arc<dyn CodeModeSessionDelegate>,
        cleanup: SessionCleanup,
        caller_cancellation: CancellationToken,
        response_tx: oneshot::Sender<Result<(), HostRequestError>>,
    },
    Execute {
        session: RemoteSession,
        request: ExecuteRequest,
        before_possible_execution: Box<dyn FnOnce() -> bool + Send>,
        on_possible_execution: Box<dyn FnOnce() + Send>,
        caller_cancellation: CancellationToken,
        response_tx: oneshot::Sender<Result<DeliveredExecute, CellStartError>>,
    },
    Wait {
        session: RemoteSession,
        request: WaitRequest,
        caller_cancellation: CancellationToken,
        response_tx: oneshot::Sender<Result<WaitOutcome, String>>,
    },
    Terminate {
        session: RemoteSession,
        cell_id: CellId,
        interrupt_cause: Option<CancellationCause>,
        response_tx: oneshot::Sender<Result<WaitOutcome, String>>,
    },
    ShutdownSession {
        session: RemoteSession,
        response_tx: oneshot::Sender<Result<(), HostRequestError>>,
    },
}

impl DriverCommand {
    pub(in crate::remote_session::connection) fn is_destructive_control(&self) -> bool {
        let kind = match self {
            Self::OpenSession { .. } => RequestKind::OpenSession,
            Self::Execute { .. } => RequestKind::Execute,
            Self::Wait { .. } => RequestKind::Wait,
            Self::Terminate { .. } => RequestKind::Terminate,
            Self::ShutdownSession { .. } => RequestKind::ShutdownSession,
        };
        kind.is_control()
    }
}

pub(in crate::remote_session::connection) enum DriverEvent {
    HostMessage(Box<HostToClient>),
    DelegateCompleted {
        id: DelegateRequestId,
        result: Result<DelegateResponse, String>,
    },
    DelegateTimeoutPause {
        id: DelegateRequestId,
        paused: bool,
    },
    RequestCancelled(RequestId),
    Failed(String),
}

pub(super) fn observer_gone<T>(token: &CancellationToken, response_tx: &oneshot::Sender<T>) -> bool {
    token.is_cancelled() || response_tx.is_closed()
}

pub(super) struct CancellableRequest {
    caller_cancellation: CancellationToken,
    watcher_stop: CancellationToken,
    reported: bool,
}

impl CancellableRequest {
    pub(super) fn new(caller_cancellation: CancellationToken) -> Self {
        Self {
            caller_cancellation,
            watcher_stop: CancellationToken::new(),
            reported: false,
        }
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.caller_cancellation.is_cancelled()
    }

    pub(super) fn observer_gone<T>(&self, response_tx: &oneshot::Sender<T>) -> bool {
        observer_gone(&self.caller_cancellation, response_tx)
    }

    pub(super) fn mark_reported(&mut self) -> bool {
        if self.reported {
            return false;
        }
        self.reported = true;
        true
    }

    pub(super) fn spawn_watcher(&self, id: RequestId, event_tx: mpsc::Sender<DriverEvent>) {
        let caller_cancellation = self.caller_cancellation.clone();
        let watcher_stop = self.watcher_stop.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = caller_cancellation.cancelled() => {
                    tokio::select! {
                        biased;
                        _ = watcher_stop.cancelled() => {}
                        _ = event_tx.send(DriverEvent::RequestCancelled(id)) => {}
                    }
                }
                _ = watcher_stop.cancelled() => {}
            }
        });
    }
}

impl Drop for CancellableRequest {
    fn drop(&mut self) {
        self.watcher_stop.cancel();
    }
}

pub(super) struct InitialResponse {
    pub(super) generation: u64,
    pub(super) cell_id: WireCellId,
    pub(super) response_tx: oneshot::Sender<Result<RuntimeResponse, String>>,
}

pub(in crate::remote_session::connection) struct DeliveredExecute {
    pub(in crate::remote_session::connection) request_id: RequestId,
    pub(in crate::remote_session::connection) started: StartedCell,
}

pub(super) struct UnclaimedExecute {
    pub(super) session: RemoteSession,
    pub(super) cell_id: WireCellId,
    pub(super) cancellation: CancellableRequest,
}

pub(super) enum PendingRequest {
    OpenSession {
        session: RemoteSession,
        delegate: Arc<dyn CodeModeSessionDelegate>,
        cleanup: SessionCleanup,
        cancellation: CancellableRequest,
        response_tx: oneshot::Sender<Result<(), HostRequestError>>,
    },
    Execute {
        session: RemoteSession,
        catalog_registration: Option<u64>,
        // Retained across dropped observers; drop only on proven pre-start Err.
        on_possible_execution: Box<dyn FnOnce() + Send>,
        response_tx: oneshot::Sender<Result<DeliveredExecute, CellStartError>>,
        initial_response_tx: oneshot::Sender<Result<RuntimeResponse, String>>,
        initial_response_rx: oneshot::Receiver<Result<RuntimeResponse, String>>,
        cancellation: CancellableRequest,
    },
    Wait {
        session: RemoteSession,
        cell_id: WireCellId,
        terminal_only: bool,
        cancellation: CancellableRequest,
        response_tx: oneshot::Sender<Result<WaitOutcome, String>>,
    },
    Terminate {
        session: RemoteSession,
        cell_id: WireCellId,
        automatic: bool,
        response_tx: oneshot::Sender<Result<WaitOutcome, String>>,
    },
    ShutdownSession {
        session: RemoteSession,
        response_tx: oneshot::Sender<Result<(), HostRequestError>>,
    },
}

pub(super) struct DeferredWait {
    pub(super) session: RemoteSession,
    pub(super) request: WireWaitRequest,
    pub(super) caller_cancellation: CancellationToken,
    pub(super) response_tx: oneshot::Sender<Result<WaitOutcome, String>>,
}

impl PendingRequest {
    pub(super) fn cancellation_mut(&mut self) -> Option<&mut CancellableRequest> {
        match self {
            Self::OpenSession { cancellation, .. }
            | Self::Execute { cancellation, .. }
            | Self::Wait { cancellation, .. } => Some(cancellation),
            Self::Terminate { .. } | Self::ShutdownSession { .. } => None,
        }
    }

    pub(super) fn fail(self, reason: String) {
        match self {
            Self::OpenSession { response_tx, .. } | Self::ShutdownSession { response_tx, .. } => {
                let _ = response_tx.send(Err(reason.into()));
            }
            Self::Execute { response_tx, on_possible_execution, .. } => {
                // Transport loss is not proof that an accepted request never ran.
                on_possible_execution();
                let _ = response_tx.send(Err(CellStartError::Unconfirmed(reason)));
            }
            Self::Wait { response_tx, .. } | Self::Terminate { response_tx, .. } => {
                let _ = response_tx.send(Err(reason));
            }
        }
    }
}
