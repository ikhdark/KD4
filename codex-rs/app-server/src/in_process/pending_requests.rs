//! Owns which embedded requests still wait for their reply.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;

use super::CONTROL_REQUEST_CAPACITY;
use super::IN_PROCESS_CHANNEL_CAPACITY;
use super::PendingClientRequestResponse;
use super::shutdown::IN_PROCESS_SHUTTING_DOWN;
use crate::error_code::internal_error;
use crate::error_code::invalid_request;
use codex_app_server_protocol_types::OverloadReason;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::overloaded_error;
use tokio::sync::oneshot;

#[derive(Default)]
pub(super) struct PendingRequests {
    responses: HashMap<RequestId, oneshot::Sender<PendingClientRequestResponse>>,
    controls: HashSet<RequestId>,
}

impl PendingRequests {
    /// Retains the waiter, or answers it with the reason for the refusal and returns false.
    pub(super) fn admit(
        &mut self,
        request_id: &RequestId,
        control: bool,
        response_tx: oneshot::Sender<PendingClientRequestResponse>,
    ) -> bool {
        let at_capacity = if control {
            self.controls.len() >= CONTROL_REQUEST_CAPACITY
        } else {
            self.responses.len().saturating_sub(self.controls.len()) >= IN_PROCESS_CHANNEL_CAPACITY
        };
        match self.responses.entry(request_id.clone()) {
            Entry::Vacant(entry) => {
                // Cancellation of a waiter does not cancel dispatched work;
                // retain its ID and capacity until the real reply arrives.
                if at_capacity {
                    let _ = response_tx.send(Err(overloaded_error(
                        OverloadReason::InFlightTaskCapacity,
                        "in-process app-server in-flight request capacity reached",
                    )));
                    return false;
                }
                entry.insert(response_tx);
                if control { self.controls.insert(request_id.clone()); }
            }
            Entry::Occupied(_) => {
                let _ = response_tx.send(Err(invalid_request(format!(
                    "duplicate request id: {request_id:?}"
                ))));
                return false;
            }
        }
        true
    }

    /// Releases the request's capacity and returns its waiter, if it was admitted.
    pub(super) fn settle(
        &mut self,
        request_id: &RequestId,
    ) -> Option<oneshot::Sender<PendingClientRequestResponse>> {
        self.controls.remove(request_id);
        self.responses.remove(request_id)
    }

    pub(super) fn fail_all_for_shutdown(self) {
        for (_, response_tx) in self.responses {
            let _ = response_tx.send(Err(internal_error(
                IN_PROCESS_SHUTTING_DOWN,
            )));
        }
    }
}
