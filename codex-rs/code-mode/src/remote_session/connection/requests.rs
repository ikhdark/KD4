//! Submit session requests and keep cancellation tied to the caller's custody.

use std::sync::Arc;
use std::time::Duration;

use codex_code_mode_protocol::CancellationCause;
use codex_code_mode_protocol::CellId;
use codex_code_mode_protocol::CodeModeSessionDelegate;
use codex_code_mode_protocol::CodeModeSessionResultFuture;
use codex_code_mode_protocol::ExecuteRequest;
use codex_code_mode_protocol::StartedCell;
use codex_code_mode_protocol::WaitOutcome;
use codex_code_mode_protocol::WaitRequest;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::Connection;
use super::OPEN_SESSION_TIMEOUT;
use super::RemoteSession;
use super::SHUTDOWN_SESSION_TIMEOUT;
use super::SessionCleanup;
use super::TERMINATE_TIMEOUT;
use super::driver;
use super::driver::DriverCommand;
use super::mark_connection_dead;
use super::within_host_budget;

struct CallerCancellation {
    token: CancellationToken,
    armed: bool,
}

struct AcceptedControlRequest<'a> {
    connection: &'a Connection,
    operation: &'a str,
    armed: bool,
}

impl Drop for AcceptedControlRequest<'_> {
    fn drop(&mut self) {
        if self.armed {
            let reason = format!(
                "stopped waiting for code-mode host to {}; effects are uncertain; closing the unobserved host connection",
                self.operation,
            );
            // The existing supervisor owns process cleanup. An accepted
            // destructive control must not outlive its observer on a reusable
            // host, even when an outer deadline cancels our inner timeout.
            mark_connection_dead(&self.connection.alive, &self.connection.failure, reason);
            self.connection.cancellation.cancel();
        }
    }
}

impl CallerCancellation {
    fn new() -> Self {
        Self::with_token(CancellationToken::new())
    }

    fn with_token(token: CancellationToken) -> Self {
        Self { token, armed: true }
    }

    fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for CallerCancellation {
    fn drop(&mut self) {
        if self.armed {
            self.token.cancel();
        }
    }
}

impl Connection {
    pub(in crate::remote_session) async fn open_session(
        &self,
        session: RemoteSession,
        delegate: Arc<dyn CodeModeSessionDelegate>,
    ) -> Result<SessionCleanup, String> {
        let cleanup = SessionCleanup::new();
        let cancellation = CallerCancellation::new();
        let (response_tx, response_rx) = oneshot::channel();
        let result = self
            .control_request(
                "open session",
                OPEN_SESSION_TIMEOUT,
                DriverCommand::OpenSession {
                    session,
                    delegate,
                    cleanup: cleanup.clone(),
                    caller_cancellation: cancellation.token(),
                    response_tx,
                },
                response_rx,
            )
            .await;
        cancellation.disarm();
        result.map_err(ControlRequestError::into_message)?;
        Ok(cleanup)
    }

    pub(in crate::remote_session) async fn execute(
        &self,
        session: RemoteSession,
        request: ExecuteRequest,
        before_possible_execution: Box<dyn FnOnce() -> bool + Send>,
        on_possible_execution: Box<dyn FnOnce() + Send>,
    ) -> Result<StartedCell, String> {
        let cancellation = CallerCancellation::new();
        let (response_tx, response_rx) = oneshot::channel();
        self.send(DriverCommand::Execute {
            session,
            request,
            before_possible_execution,
            on_possible_execution,
            caller_cancellation: cancellation.token(),
            response_tx,
        })
        .await?;
        let delivered = match self.receive(response_rx).await {
            Ok(delivered) => delivered,
            Err(err) => {
                cancellation.disarm();
                return Err(err);
            }
        };
        // Record the exact claim before exposing StartedCell, without an
        // await that could let caller cancellation abandon the admitted cell.
        if !self.execute_claims.submit(delivered.request_id) {
            return Err(self.failure_message());
        }
        cancellation.disarm();
        Ok(delivered.started)
    }

    pub(in crate::remote_session) fn cell_is_current(session: &RemoteSession, cell_id: &CellId) -> bool {
        driver::remote_cell_id(session, cell_id).is_ok()
    }

    /// Return only a post-submission response future for retained observation.
    pub(in crate::remote_session) async fn submit_wait(
        self: &Arc<Self>,
        session: RemoteSession,
        request: WaitRequest,
        release: CancellationToken,
    ) -> Result<CodeModeSessionResultFuture<'static, WaitOutcome>, String> {
        let cancellation = CallerCancellation::with_token(release.child_token());
        let (response_tx, response_rx) = oneshot::channel();
        self.send(DriverCommand::Wait {
            session,
            request,
            caller_cancellation: cancellation.token(),
            response_tx,
        })
        .await?;
        let connection = Arc::clone(self);
        Ok(Box::pin(async move {
            let result = connection.receive(response_rx).await;
            cancellation.disarm();
            result
        }))
    }

    pub(in crate::remote_session) async fn terminate(
        &self,
        session: RemoteSession,
        cell_id: CellId,
        interrupt_cause: Option<CancellationCause>,
    ) -> Result<WaitOutcome, String> {
        let (response_tx, response_rx) = oneshot::channel();
        self.control_request(
            "terminate cell",
            TERMINATE_TIMEOUT,
            DriverCommand::Terminate {
                session,
                cell_id,
                interrupt_cause: interrupt_cause.filter(|_| self.interrupt_cause_supported),
                response_tx,
            },
            response_rx,
        )
        .await
        .map_err(ControlRequestError::into_message)
    }

    pub(in crate::remote_session) async fn shutdown_session(&self, session: RemoteSession) -> Result<(), ControlRequestError> {
        let (response_tx, response_rx) = oneshot::channel();
        self.control_request(
            "shutdown session",
            SHUTDOWN_SESSION_TIMEOUT,
            DriverCommand::ShutdownSession {
                session,
                response_tx,
            },
            response_rx,
        )
        .await
    }

    async fn control_request<T>(
        &self,
        operation: &str,
        timeout: Duration,
        command: DriverCommand,
        response_rx: oneshot::Receiver<Result<T, String>>,
    ) -> Result<T, ControlRequestError> {
        let destructive = matches!(
            &command,
            DriverCommand::Terminate { .. } | DriverCommand::ShutdownSession { .. }
        );
        let mut accepted = AcceptedControlRequest {
            connection: self,
            operation,
            armed: false,
        };
        let mut submitted = false;
        let result = within_host_budget(operation, timeout, async {
            self.send(command).await?;
            submitted = true;
            // No await separates command acceptance from cleanup ownership.
            // OpenSession retains its existing abandoned-session cleanup.
            accepted.armed = destructive;
            self.receive(response_rx).await
        })
        .await;
        accepted.armed = false;
        match result {
            Some(result) => result.map_err(ControlRequestError::Failed),
            None if !submitted => Err(ControlRequestError::SubmissionTimeout(format!(
                "timed out submitting code-mode request to {operation}; no command was accepted"
            ))),
            None => {
                let reason = format!(
                    "timed out waiting for code-mode host to {operation}; effects are uncertain; closing the unresponsive host connection"
                );
                // The supervisor retains process custody. Do not leave an
                // unacknowledged control operation on a reusable connection.
                mark_connection_dead(&self.alive, &self.failure, reason.clone());
                self.cancellation.cancel();
                Err(ControlRequestError::Failed(reason))
            }
        }
    }

    async fn send(&self, command: DriverCommand) -> Result<(), String> {
        if !self.is_alive() {
            return Err(self.failure_message());
        }
        self.command_tx
            .send(command)
            .await
            .map_err(|_| self.failure_message())
    }

    async fn receive<T>(
        &self,
        response_rx: oneshot::Receiver<Result<T, String>>,
    ) -> Result<T, String> {
        response_rx.await.map_err(|_| self.failure_message())?
    }

    fn failure_message(&self) -> String {
        self.failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| "code-mode host connection closed".to_string())
    }
}

pub(in crate::remote_session) enum ControlRequestError {
    SubmissionTimeout(String),
    Failed(String),
}

impl ControlRequestError {
    pub(in crate::remote_session) fn into_message(self) -> String {
        match self {
            Self::SubmissionTimeout(message) | Self::Failed(message) => message,
        }
    }
}
