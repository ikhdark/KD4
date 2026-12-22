use std::sync::Arc;

use codex_code_mode_protocol::CancellationCause;
use codex_code_mode_protocol::CellId;
use codex_code_mode_protocol::CodeModeSessionDelegate;
use codex_code_mode_protocol::ExecuteRequest;
use codex_code_mode_protocol::WaitOutcome;
use codex_code_mode_protocol::WaitRequest;
use codex_code_mode_protocol::host::ClientToHost;
use codex_code_mode_protocol::host::EncodedFrame;
use codex_code_mode_protocol::host::HostRequest;
use codex_code_mode_protocol::host::LifecycleStage;
use codex_code_mode_protocol::host::WireWaitRequest;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::ConnectionDriver;
use super::cell_ids::remote_cell_id;
use super::cell_ids::remote_wait_request;
use super::messages::CancellableRequest;
use super::messages::DeferredWait;
use super::messages::DeliveredExecute;
use super::messages::DriverCommand;
use super::messages::PendingRequest;
use super::messages::RemoteSession;
use super::messages::observer_gone;

impl ConnectionDriver {
    pub(super) fn handle_command(&mut self, command: DriverCommand) -> bool {
        if let Some(error) = self.admission_error(command.is_destructive_control()) {
            match command {
                DriverCommand::ShutdownSession { response_tx, .. }
                    if self.lifecycle.is_alive() => {
                    // Capacity refusal has no host effects, but storage still
                    // belongs to the session. Keep its existing close observer
                    // and host lease alive until shutdown can be admitted.
                    let _ = response_tx.send(Err(codex_code_mode_protocol::host::SESSION_SHUTDOWN_PENDING.into()));
                }
                DriverCommand::OpenSession { response_tx, .. }
                | DriverCommand::ShutdownSession { response_tx, .. } => { let _ = response_tx.send(Err(error)); }
                DriverCommand::Execute { response_tx, .. } => { let _ = response_tx.send(Err(error)); }
                DriverCommand::Wait { response_tx, .. }
                | DriverCommand::Terminate { response_tx, .. } => { let _ = response_tx.send(Err(error)); }
            }
            return true;
        }
        match command {
            DriverCommand::OpenSession {
                session,
                delegate,
                cleanup,
                caller_cancellation,
                response_tx,
            } => self.open_session(session, delegate, cleanup, caller_cancellation, response_tx),
            DriverCommand::Execute {
                session,
                request,
                before_possible_execution,
                on_possible_execution,
                caller_cancellation,
                response_tx,
            } => self.execute(
                session,
                request,
                before_possible_execution,
                on_possible_execution,
                caller_cancellation,
                response_tx,
            ),
            DriverCommand::Wait {
                session,
                request,
                caller_cancellation,
                response_tx,
            } => self.wait(session, request, caller_cancellation, response_tx),
            DriverCommand::Terminate {
                session,
                cell_id,
                interrupt_cause,
                response_tx,
            } => self.terminate(session, cell_id, interrupt_cause, response_tx),
            DriverCommand::ShutdownSession {
                session,
                response_tx,
            } => self.shutdown_session(session, response_tx),
        }
    }

    fn open_session(
        &mut self,
        session: RemoteSession,
        delegate: Arc<dyn CodeModeSessionDelegate>,
        cleanup: super::cleanup::SessionCleanup,
        caller_cancellation: CancellationToken,
        response_tx: oneshot::Sender<Result<(), String>>,
    ) -> bool {
        if self.sessions.contains(&session.id) || self.requests.contains_pending_open(&session) {
            let _ = response_tx.send(Err(format!(
                "code-mode session {} is already open",
                session.id
            )));
            return true;
        }
        let request_id = match self.requests.allocate_id() {
            Ok(id) => id,
            Err(err) => {
                let _ = response_tx.send(Err(err));
                return false;
            }
        };
        let message = ClientToHost::Request {
            id: request_id,
            request: HostRequest::OpenSession {
                session_id: session.id.clone(),
            },
        };
        let frame = match EncodedFrame::encode(&message) {
            Ok(frame) => frame,
            Err(err) => {
                let _ = response_tx.send(Err(format!(
                    "failed to encode code-mode open-session request: {err}"
                )));
                return true;
            }
        };
        let cancellation = CancellableRequest::new(caller_cancellation);
        tracing::debug!(?request_id, session_id = ?session.id, stage = LifecycleStage::OpenQueued.as_str(),
            "code-mode host lifecycle");
        self.requests.insert_pending(
            request_id,
            PendingRequest::OpenSession {
                session,
                delegate,
                cleanup,
                cancellation,
                response_tx,
            },
            &self.event_tx,
        );
        self.queue_frame(frame)
    }

    fn execute(
        &mut self,
        session: RemoteSession,
        mut request: ExecuteRequest,
        before_possible_execution: Box<dyn FnOnce() -> bool + Send>,
        on_possible_execution: Box<dyn FnOnce() + Send>,
        caller_cancellation: CancellationToken,
        response_tx: oneshot::Sender<Result<DeliveredExecute, String>>,
    ) -> bool {
        let catalog_slot = match self.sessions.require_ready(&session) {
            Ok(slot) => slot,
            Err(err) => {
                let _ = response_tx.send(Err(err));
                return true;
            }
        };
        if request.state_path.is_some() && !self.capabilities.named_state_snapshots {
            let _ = response_tx.send(Err(
                "code-mode host does not support named-state snapshots; no cell started".into(),
            ));
            return true;
        }
        if observer_gone(&caller_cancellation, &response_tx) {
            let _ = response_tx.send(Err(super::REQUEST_CANCELLED.to_string()));
            return true;
        }
        let mut replacement = None;
        let catalog = if self.capabilities.tool_catalog_references {
            match catalog_slot.as_ref() {
                Some(previous) if previous.confirmed && previous.tools == request.enabled_tools => {
                    request.enabled_tools = Arc::from([]);
                    Some(codex_code_mode_protocol::host::WireToolCatalog {
                        revision: previous.revision,
                        register: false,
                    })
                }
                previous => {
                    let Some(revision) =
                        previous.map_or(Some(1), |catalog| catalog.revision.checked_add(1))
                    else {
                        let _ = response_tx.send(Err(
                            "code-mode tool catalog revision exhausted; no cell started".into(),
                        ));
                        return true;
                    };
                    replacement = Some(super::ClientToolCatalog {
                        revision,
                        tools: Arc::clone(&request.enabled_tools),
                        confirmed: false,
                    });
                    Some(codex_code_mode_protocol::host::WireToolCatalog {
                        revision,
                        register: true,
                    })
                }
            }
        } else {
            None
        };
        let mut request: codex_code_mode_protocol::host::WireExecuteRequest =
            match request.try_into() {
                Ok(request) => request,
                Err(err) => {
                    let _ = response_tx.send(Err(format!(
                        "failed to encode code-mode execute request: {err}"
                    )));
                    return true;
                }
            };
        request.catalog = catalog;
        let request_id = match self.requests.allocate_id() {
            Ok(id) => id,
            Err(err) => {
                let _ = response_tx.send(Err(err));
                return false;
            }
        };
        let message = ClientToHost::Request {
            id: request_id,
            request: HostRequest::Execute {
                session_id: session.id.clone(),
                request,
            },
        };
        let frame = match EncodedFrame::encode(&message) {
            Ok(frame) => frame,
            Err(err) => {
                let _ = response_tx.send(Err(format!(
                    "code-mode execute request exceeds the IPC frame limit: {err}"
                )));
                return true;
            }
        };
        if observer_gone(&caller_cancellation, &response_tx) {
            let _ = response_tx.send(Err(super::REQUEST_CANCELLED.to_string()));
            return true;
        }
        // Record the possibility before publishing any wire or catalog
        // effects. The session refuses if this generation has already retired.
        if !before_possible_execution() {
            let _ = response_tx.send(Err(
                "code-mode host connection closed before cell admission".to_string(),
            ));
            return true;
        }
        let (initial_response_tx, initial_response_rx) = oneshot::channel();
        let catalog_registration = replacement.as_ref().map(|catalog| catalog.revision);
        if let Some(replacement) = replacement {
            // Keep the issued revision monotonic, but do not send references
            // until the host confirms admission of this exact registration.
            *catalog_slot = Some(replacement);
        }
        let cancellation = CancellableRequest::new(caller_cancellation);
        self.requests.insert_pending(
            request_id,
            PendingRequest::Execute {
                session,
                catalog_registration,
                on_possible_execution,
                response_tx,
                initial_response_tx,
                initial_response_rx,
                cancellation,
            },
            &self.event_tx,
        );
        self.queue_frame(frame)
    }

    fn wait(
        &mut self,
        session: RemoteSession,
        mut request: WaitRequest,
        caller_cancellation: CancellationToken,
        response_tx: oneshot::Sender<Result<WaitOutcome, String>>,
    ) -> bool {
        if let Err(err) = self.sessions.require_ready(&session) {
            let _ = response_tx.send(Err(err));
            return true;
        }
        if !self.capabilities.receipt_recovery {
            if request
                .recovery
                .as_ref()
                .is_some_and(|recovery| recovery.terminal_only)
            {
                let _ = response_tx.send(Err(
                    "code-mode host does not support terminal receipt recovery".into(),
                ));
                return true;
            }
            // Retain the legacy V1 request shape. The normal generation fence
            // still rejects stale IDs when receipt recovery is unsupported.
            request.recovery = None;
        }
        let request = match remote_wait_request(&session, request) {
            Ok(request) => request,
            Err(err) => {
                let _ = response_tx.send(Err(err));
                return true;
            }
        };
        if observer_gone(&caller_cancellation, &response_tx) {
            let _ = response_tx.send(Err(super::REQUEST_CANCELLED.to_string()));
            return true;
        }
        if self.requests.has_cancelled_wait(&session, &request.cell_id) {
            let id = match self.requests.allocate_id() {
                Ok(id) => id,
                Err(err) => {
                    let _ = response_tx.send(Err(err));
                    return false;
                }
            };
            self.requests.push_deferred_wait(
                id,
                DeferredWait {
                    session,
                    request,
                    caller_cancellation,
                    response_tx,
                },
                &self.event_tx,
            );
            return true;
        }
        self.start_wait(session, request, caller_cancellation, response_tx)
    }

    pub(super) fn start_wait(
        &mut self,
        session: RemoteSession,
        request: WireWaitRequest,
        caller_cancellation: CancellationToken,
        response_tx: oneshot::Sender<Result<WaitOutcome, String>>,
    ) -> bool {
        let cell_id = request.cell_id.clone();
        let terminal_only = request
            .recovery
            .as_ref()
            .is_some_and(|recovery| recovery.terminal_only);
        self.send_request(
            HostRequest::Wait {
                session_id: session.id.clone(),
                request,
            },
            PendingRequest::Wait {
                session,
                cell_id,
                terminal_only,
                cancellation: CancellableRequest::new(caller_cancellation),
                response_tx,
            },
        )
    }

    fn terminate(
        &mut self,
        session: RemoteSession,
        cell_id: CellId,
        interrupt_cause: Option<CancellationCause>,
        response_tx: oneshot::Sender<Result<WaitOutcome, String>>,
    ) -> bool {
        if let Err(err) = self.sessions.require_ready(&session) {
            let _ = response_tx.send(Err(err));
            return true;
        }
        let cell_id = match remote_cell_id(&session, &cell_id) {
            Ok(cell_id) => cell_id,
            Err(err) => {
                let _ = response_tx.send(Err(err));
                return true;
            }
        };
        let pending_cell_id = cell_id.clone();
        self.send_request(
            HostRequest::Terminate {
                session_id: session.id.clone(),
                cell_id,
                interrupt_cause: interrupt_cause
                    .filter(|_| self.capabilities.interrupt_cause_supported),
            },
            PendingRequest::Terminate {
                session,
                cell_id: pending_cell_id,
                automatic: false,
                response_tx,
            },
        )
    }

    fn shutdown_session(
        &mut self,
        session: RemoteSession,
        response_tx: oneshot::Sender<Result<(), String>>,
    ) -> bool {
        if let Err(err) = self.sessions.begin_shutdown(&session) {
            let _ = response_tx.send(Err(err));
            return true;
        }
        self.send_request(
            HostRequest::ShutdownSession {
                session_id: session.id.clone(),
            },
            PendingRequest::ShutdownSession {
                session,
                response_tx,
            },
        )
    }

    pub(super) fn send_request(&mut self, request: HostRequest, pending: PendingRequest) -> bool {
        self.send_request_with_permit(request, pending, None)
    }

    pub(super) fn send_request_with_permit(
        &mut self,
        request: HostRequest,
        pending: PendingRequest,
        permit: Option<tokio::sync::mpsc::OwnedPermit<super::DriverOutgoingFrame>>,
    ) -> bool {
        let request_id = match self.requests.allocate_id() {
            Ok(id) => id,
            Err(err) => {
                pending.fail(err);
                return false;
            }
        };
        let message = ClientToHost::Request {
            id: request_id,
            request,
        };
        let frame = match EncodedFrame::encode(&message) {
            Ok(frame) => frame,
            Err(err) => {
                pending.fail(format!(
                    "code-mode request exceeds the IPC frame limit: {err}"
                ));
                return true;
            }
        };
        self.requests
            .insert_pending(request_id, pending, &self.event_tx);
        if let Some(permit) = permit {
            permit.send(super::DriverOutgoingFrame::plain(frame));
            true
        } else {
            self.queue_frame(frame)
        }
    }
}
