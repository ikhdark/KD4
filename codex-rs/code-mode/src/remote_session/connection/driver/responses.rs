//! Matching host replies to pending requests.

use std::time::Duration;

use codex_code_mode_protocol::CellStartError;
use codex_code_mode_protocol::StartedCell;
use codex_code_mode_protocol::WaitOutcome;
use codex_code_mode_protocol::host::ControlStatus;
use codex_code_mode_protocol::host::HostRequestError;
use codex_code_mode_protocol::host::HostResponse;
use codex_code_mode_protocol::host::HostToClient;
use codex_code_mode_protocol::host::LifecycleStage;
use codex_code_mode_protocol::host::RequestId;
use codex_code_mode_protocol::host::WireCellId;
use tokio::sync::oneshot;

use super::ConnectionDriver;
use super::cell_ids::public_runtime_response;
use super::cell_ids::public_wait_outcome;
use super::cell_ids::runtime_response_cell_id;
use super::cell_ids::wait_outcome_cell_id;
use super::messages::DeliveredExecute;
use super::messages::InitialResponse;
use super::messages::PendingRequest;
use super::messages::RemoteSession;
use super::messages::UnclaimedExecute;
use super::messages::observer_gone;
use super::session_registry::CellAdmissionError;

// Both wait and terminate acknowledge the requested wire cell. Validate
// identity before remapping the generation or accepting a recovered receipt.
fn checked_cell_response(response: HostResponse, expected: &WireCellId) -> Result<WaitOutcome, String> {
    let HostResponse::WaitCompleted { outcome } = response else {
        return Err("code-mode host returned an invalid cell response".to_string());
    };
    let actual = wait_outcome_cell_id(&outcome);
    if actual != expected {
        return Err(format!(
            "code-mode host returned cell {} for request targeting {}",
            actual.as_str(),
            expected.as_str()
        ));
    }
    Ok(outcome.into())
}

impl ConnectionDriver {
    fn fail_response<T, E: From<String>>(&mut self, tx: oneshot::Sender<Result<T, E>>, reason: String) -> bool {
        let _ = tx.send(Err(reason.clone().into()));
        self.fail(reason);
        false
    }

    /// The host claimed a start that this connection cannot use.
    fn fail_start<T>(&mut self, tx: oneshot::Sender<Result<T, CellStartError>>, reason: String) -> bool {
        let _ = tx.send(Err(CellStartError::Unconfirmed(reason.clone())));
        self.fail(reason);
        false
    }

    fn resume_deferred_waits(&mut self, session: &RemoteSession, cell_id: &WireCellId) -> bool {
        while let Some(wait) = self.requests.pop_ready_deferred_wait(session, cell_id) {
            if observer_gone(&wait.caller_cancellation, &wait.response_tx) {
                let _ = wait.response_tx.send(Err(super::REQUEST_CANCELLED.to_string()));
                continue;
            }
            if !self.start_wait(
                wait.session,
                wait.request,
                wait.caller_cancellation,
                wait.response_tx,
            ) {
                return false;
            }
        }
        true
    }

    pub(super) fn handle_host_message(&mut self, message: HostToClient) -> bool {
        match message {
            HostToClient::Response { id, result } => {
                self.complete_request(id, result.into_result().map_err(HostRequestError::Failed))
            }
            HostToClient::ControlStatus { id, status } => {
                self.complete_request(id, Err(HostRequestError::Status(status)))
            }
            HostToClient::InitialResponse { id, result } => {
                self.complete_initial_response(id, result.into_result())
            }
            HostToClient::DelegateRequest {
                id,
                session_id,
                request,
            } => self.start_delegate(id, session_id, request),
            HostToClient::CancelDelegateRequest { id, cause } => {
                self.delegates.cancel(id, cause);
                true
            }
            HostToClient::NestedParentJoined {
                session_id,
                cell_id,
                runtime_tool_call_id,
                observation,
            } => {
                if !runtime_tool_call_id.is_empty()
                    && runtime_tool_call_id.len() <= 256
                    && let Ok(target) = self.sessions.delegate_target(&session_id, &cell_id)
                    && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        match observation.to_local() {
                            Some((start, end)) => target.delegate.nested_parent_joined(
                                &target.cell_id, &runtime_tool_call_id, start, end,
                            ),
                            None => target.delegate.nested_parent_unavailable(
                                &target.cell_id, &runtime_tool_call_id, codex_code_mode_protocol::host::NestedParentGap::TimingUnavailable,
                            ),
                        }
                    }))
                    .is_err()
                {
                    // Timing is observational. Losing one sample must not
                    // disrupt the cell or other sessions on this connection.
                    tracing::warn!(%session_id, cell_id = cell_id.as_str(), "code-mode nested parent join callback panicked");
                }
                true
            }
            HostToClient::NestedParentUnavailable { session_id, cell_id, runtime_tool_call_id, reason } => {
                if !runtime_tool_call_id.is_empty()
                    && runtime_tool_call_id.len() <= 256
                    && let Ok(target) = self.sessions.delegate_target(&session_id, &cell_id)
                    && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        target.delegate.nested_parent_unavailable(&target.cell_id, &runtime_tool_call_id, reason);
                    })).is_err()
                {
                    tracing::warn!(%session_id, "nested parent gap callback panicked");
                }
                true
            }
            HostToClient::CellClosed {
                session_id,
                cell_id,
            } => self.close_cell(session_id, cell_id),
            HostToClient::HostHello(_) | HostToClient::HandshakeRejected { .. } => {
                self.fail("code-mode host sent a second handshake response".to_string());
                false
            }
        }
    }

    fn complete_request(&mut self, id: RequestId, result: Result<HostResponse, HostRequestError>) -> bool {
        let Some(pending) = self.requests.remove_pending(id) else {
            self.fail(format!("code-mode host returned unknown request ID {id:?}"));
            return false;
        };
        if let Err(HostRequestError::Status(status)) = &result {
            let valid = match status {
                ControlStatus::RequestCapacity => !matches!(pending, PendingRequest::ShutdownSession { .. }),
                ControlStatus::SessionOpenCapacity => matches!(pending, PendingRequest::OpenSession { .. }),
                ControlStatus::SessionShutdownPending => matches!(pending, PendingRequest::ShutdownSession { .. }),
            };
            if !valid {
                // A mismatched status is no proof of non-admission.
                let reason = format!("code-mode host returned invalid control status {status:?} for request {id:?}");
                pending.fail(reason.clone());
                self.fail(reason);
                return false;
            }
        }
        match pending {
            PendingRequest::OpenSession {
                session,
                delegate,
                cleanup,
                cancellation,
                response_tx,
            } => match result {
                Ok(HostResponse::SessionReady { session_id }) if session_id == session.id => {
                    tracing::debug!(request_id = ?id, ?session_id, stage = LifecycleStage::OpenAcknowledged.as_str(),
                        "code-mode host lifecycle");
                    let abandoned = cancellation.observer_gone(&response_tx);
                    self.sessions
                        .insert_ready(session.clone(), delegate, cleanup);
                    if abandoned || response_tx.send(Ok(())).is_err() {
                        return self.shutdown_abandoned_session(session);
                    }
                }
                Ok(_) => {
                    let reason =
                        "code-mode host returned an invalid open-session response".to_string();
                    return self.fail_response(response_tx, reason);
                }
                Err(err) => {
                    let _ = response_tx.send(Err(err));
                }
            },
            PendingRequest::Execute {
                session,
                catalog_registration,
                on_possible_execution,
                response_tx,
                initial_response_tx,
                initial_response_rx,
                mut cancellation,
            } => match result {
                Ok(HostResponse::ExecutionStarted { cell_id }) => {
                    on_possible_execution();
                    // The host owns a checked, never-reused ID sequence. Retain only live
                    // IDs so client memory scales with concurrency, not session lifetime.
                    let remote_cell_id = cell_id.clone();
                    let public_id = match self.sessions.admit_cell(
                        &session,
                        cell_id,
                        catalog_registration,
                    ) {
                        Ok(public_id) => public_id,
                        Err(CellAdmissionError::MissingSession) => {
                            let _ = response_tx.send(Err(CellStartError::Unconfirmed(
                                "code-mode session closed during execute".to_string(),
                            )));
                            return true;
                        }
                        Err(CellAdmissionError::DuplicateCell) => {
                            let reason = format!(
                                "code-mode host reused live cell {} in session {}",
                                remote_cell_id.as_str(),
                                session.id
                            );
                            return self.fail_start(response_tx, reason);
                        }
                    };
                    self.requests.insert_initial_response(
                        id,
                        InitialResponse {
                            generation: session.generation,
                            cell_id: remote_cell_id.clone(),
                            response_tx: initial_response_tx,
                        },
                    );
                    let started = StartedCell::from_result_receiver(public_id, initial_response_rx);
                    let delivered = DeliveredExecute {
                        request_id: id,
                        started,
                    };
                    if cancellation.observer_gone(&response_tx)
                        || response_tx.send(Ok(delivered)).is_err()
                    {
                        // The token can fire before its watcher event arrives.
                        if cancellation.is_cancelled()
                            && cancellation.mark_reported()
                            && !self.send_cancel_request(id)
                        {
                            return false;
                        }
                        return self.terminate_abandoned_cell(session, remote_cell_id);
                    }
                    self.requests.insert_unclaimed_execute(
                        id,
                        UnclaimedExecute {
                            session,
                            cell_id: remote_cell_id,
                            cancellation,
                        },
                    );
                }
                Ok(_) => {
                    let reason = "code-mode host returned an invalid execute response".to_string();
                    on_possible_execution();
                    return self.fail_start(response_tx, reason);
                }
                Err(err) => {
                    // Execute errors are pre-start refusals. A missing/invalid
                    // reply uses the conservative possible-execution callback.
                    let _ = response_tx.send(Err(CellStartError::NotStarted(err.into_message())));
                }
            },
            PendingRequest::Wait {
                session,
                cell_id,
                terminal_only,
                cancellation: _,
                response_tx,
            } => {
                let result = match result {
                    Ok(response) => {
                        let outcome = match checked_cell_response(response, &cell_id) {
                            Ok(outcome) => outcome,
                            Err(reason) => return self.fail_response(response_tx, reason),
                        };
                        if terminal_only {
                            if matches!(&outcome, WaitOutcome::LiveCell(response) if !response.is_terminal()) {
                                let reason = "receipt recovery returned a live cell across the generation fence".to_string();
                                return self.fail_response(response_tx, reason);
                            }
                            Ok(outcome)
                        } else {
                            Ok(public_wait_outcome(session.generation, outcome))
                        }
                    }
                    Err(err) => Err(err.into_message()),
                };
                let _ = response_tx.send(result);
                return self.resume_deferred_waits(&session, &cell_id);
            }
            PendingRequest::Terminate {
                session,
                cell_id,
                automatic,
                response_tx,
            } => {
                let result = match result {
                    Ok(response) => match checked_cell_response(response, &cell_id) {
                        Ok(outcome) => public_wait_outcome(session.generation, outcome),
                        Err(reason) => return self.fail_response(response_tx, reason),
                    },
                    Err(err) => {
                        let at_capacity = matches!(err, HostRequestError::Status(ControlStatus::RequestCapacity));
                        let err = err.into_message();
                        let _ = response_tx.send(Err(err.clone()));
                        if automatic {
                            // The host reports this only before admission.
                            // The host's last permit may still be unwinding
                            // after its response reached us, so retry cleanup.
                            if at_capacity {
                                self.requests.schedule_abandoned_termination(
                                    session,
                                    cell_id,
                                    Duration::from_millis(100),
                                );
                                return true;
                            }
                            self.fail(format!("code-mode abandoned-cell cleanup failed: {err}; external effects are unknown; do not replay work"));
                            return false;
                        }
                        return true;
                    }
                };
                let _ = response_tx.send(Ok(result));
            }
            PendingRequest::ShutdownSession {
                session,
                response_tx,
            } => {
                let retry_delay = self.requests.finish_abandoned_shutdown(id, &session);
                match result {
                    Ok(HostResponse::SessionClosed { session_id }) if session_id == session.id => {
                        self.close_session_locally(&session.id);
                        let _ = response_tx.send(Ok(()));
                    }
                    Err(err @ HostRequestError::Status(ControlStatus::SessionShutdownPending)) => {
                        // The host answered and still owns admitted storage. Keep
                        // the session fenced, but do not kill its publisher.
                        if let Some(delay) = retry_delay {
                            self.requests.schedule_abandoned_shutdown(session, delay, false);
                        } else {
                            let _ = response_tx.send(Err(err));
                        }
                    }
                    Ok(_) => {
                        let err = "code-mode host returned an invalid shutdown response".to_string();
                        return self.fail_response(response_tx, err);
                    }
                    Err(err) => {
                        return self.fail_response(response_tx, err.into_message());
                    }
                }
            }
        }
        true
    }

    fn complete_initial_response(
        &mut self,
        id: RequestId,
        result: Result<codex_code_mode_protocol::host::WireRuntimeResponse, String>,
    ) -> bool {
        let Some(initial) = self.requests.remove_initial_response(id) else {
            self.fail(format!(
                "code-mode host returned initial response for unknown request ID {id:?}"
            ));
            return false;
        };
        let response = match result {
            Ok(response) if runtime_response_cell_id(&response) == &initial.cell_id => {
                Ok(public_runtime_response(initial.generation, response.into()))
            }
            Ok(response) => {
                let reason = format!(
                    "code-mode host returned initial response for cell {} instead of {}",
                    runtime_response_cell_id(&response).as_str(),
                    initial.cell_id.as_str()
                );
                return self.fail_response(initial.response_tx, reason);
            }
            Err(err) => Err(err),
        };
        let _ = initial.response_tx.send(response);
        true
    }
}
