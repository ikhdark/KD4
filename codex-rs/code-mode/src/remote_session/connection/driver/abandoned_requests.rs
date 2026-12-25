//! Owns cleanup of requests whose caller has gone.

use std::time::Duration;

use codex_code_mode_protocol::host::ClientToHost;
use codex_code_mode_protocol::host::EncodedFrame;
use codex_code_mode_protocol::host::HostRequest;
use codex_code_mode_protocol::host::RequestId;
use codex_code_mode_protocol::host::WireCellId;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::remote_session::connection::driver::ConnectionDriver;
use crate::remote_session::connection::driver::messages::PendingRequest;
use crate::remote_session::connection::driver::messages::RemoteSession;
use crate::remote_session::connection::driver::request_tracker::AbandonedControl;
use crate::remote_session::connection::driver::request_tracker::CancellationAction;

impl ConnectionDriver {
    pub(in crate::remote_session::connection::driver) fn cancel_request(&mut self, id: RequestId) -> bool {
        self.requests
            .mark_cancelled(id)
            .is_none_or(|action| self.apply_cancellation(action))
    }

    fn apply_cancellation(&mut self, action: CancellationAction) -> bool {
        match action {
            CancellationAction::Send(id) => self.send_cancel_request(id),
            CancellationAction::DropWait(wait) => {
                let _ = wait.response_tx.send(Err(crate::remote_session::connection::driver::REQUEST_CANCELLED.to_string()));
                true
            }
            CancellationAction::Terminate {
                request_id,
                execute,
            } => {
                if !self.send_cancel_request(request_id) {
                    return false;
                }
                self.terminate_abandoned_cell(execute.session, execute.cell_id)
            }
        }
    }

    pub(super) fn send_cancel_request(&mut self, id: RequestId) -> bool {
        let frame = match EncodedFrame::encode(&ClientToHost::CancelRequest { id }) {
            Ok(frame) => frame,
            Err(err) => {
                self.fail(format!(
                    "failed to encode code-mode cancellation request: {err}"
                ));
                return false;
            }
        };
        self.queue_frame(frame)
    }

    pub(super) fn shutdown_abandoned_session(&mut self, session: RemoteSession) -> bool {
        let Ok(should_shutdown) = self.sessions.begin_shutdown(&session) else {
            self.fail(format!(
                "code-mode host committed abandoned session {} without local state",
                session.id
            ));
            return false;
        };
        if !should_shutdown {
            return true;
        }
        self.requests.schedule_abandoned_shutdown(session, Duration::from_millis(100), true);
        true
    }

    pub(in crate::remote_session::connection::driver) fn send_abandoned_control(
        &mut self,
        permit: mpsc::OwnedPermit<crate::remote_session::connection::driver::DriverOutgoingFrame>,
    ) -> bool {
        match self.requests.take_due_abandoned_control() {
            Some(AbandonedControl::Shutdown(session, delay)) => {
                // Never send an old cleanup against a replacement session.
                if self.sessions.begin_shutdown(&session).is_err() {
                    return true;
                }
                self.send_abandoned_shutdown(session, delay, permit)
            }
            Some(AbandonedControl::Terminate(session, cell_id)) => {
                // A terminal receipt or session shutdown may already own the
                // cleanup that was waiting for a control slot.
                if self.sessions.require_ready(&session).is_err()
                    || self.sessions.delegate_target(&session.id, &cell_id).is_err()
                {
                    return true;
                }
                let (response_tx, response_rx) = oneshot::channel();
                drop(response_rx);
                self.send_request_with_permit(
                    HostRequest::Terminate {
                        session_id: session.id.clone(),
                        cell_id: cell_id.clone(),
                        interrupt_cause: None,
                    },
                    PendingRequest::Terminate {
                        session,
                        cell_id,
                        automatic: true,
                        response_tx,
                    },
                    Some(permit),
                )
            }
            None => true,
        }
    }

    fn send_abandoned_shutdown(
        &mut self,
        session: RemoteSession,
        delay: Duration,
        permit: mpsc::OwnedPermit<crate::remote_session::connection::driver::DriverOutgoingFrame>,
    ) -> bool {
        let id = match self.requests.allocate_id() {
            Ok(id) => id,
            Err(err) => {
                self.fail(err);
                return false;
            }
        };
        let frame = match EncodedFrame::encode(&ClientToHost::Request {
            id,
            request: HostRequest::ShutdownSession {
                session_id: session.id.clone(),
            },
        }) {
            Ok(frame) => frame,
            Err(err) => {
                self.fail(format!(
                    "failed to encode code-mode abandoned-session shutdown: {err}"
                ));
                return false;
            }
        };
        let (response_tx, response_rx) = oneshot::channel();
        drop(response_rx);
        self.requests.track_abandoned_shutdown(id, session.clone(), delay);
        self.requests.insert_pending(
            id,
            PendingRequest::ShutdownSession {
                session,
                response_tx,
            },
            &self.event_tx,
        );
        permit.send(crate::remote_session::connection::driver::DriverOutgoingFrame::plain(frame));
        true
    }

    pub(super) fn terminate_abandoned_cell(&mut self, session: RemoteSession, cell_id: WireCellId) -> bool {
        let Some(is_closing) = self.sessions.is_closing(&session.id) else {
            self.fail(format!(
                "code-mode host admitted an abandoned cell in unknown session {}",
                session.id
            ));
            return false;
        };
        if is_closing {
            return true;
        }
        self.requests.schedule_abandoned_termination(session, cell_id, Duration::ZERO);
        true
    }
}
