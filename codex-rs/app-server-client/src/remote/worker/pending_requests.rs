//! Owns the request IDs that are dispatched and still awaiting a reply.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;

use codex_app_server_protocol_types::RequestId;

use crate::command::CONTROL_REQUEST_CAPACITY;
use crate::command::ResponseSender;

#[derive(Default)]
pub(super) struct PendingRemoteRequests {
    // Keep dispatched IDs reserved through caller cancellation: a late reply
    // must not be routed to a newer request with the same ID.
    pub(super) responses: HashMap<RequestId, ResponseSender>,
    pub(super) control_requests: HashSet<RequestId>,
    pub(super) possible_waiters: BTreeSet<RequestId>,
}

impl PendingRemoteRequests {
    pub(super) fn contains_key(&self, id: &RequestId) -> bool {
        self.responses.contains_key(id)
    }

    pub(super) fn at_capacity(&self, control: bool, channel_capacity: usize) -> bool {
        if control {
            self.control_requests.len() >= CONTROL_REQUEST_CAPACITY
        } else {
            self.responses.len().saturating_sub(self.control_requests.len()) >= channel_capacity
        }
    }

    pub(super) fn insert(&mut self, id: RequestId, sender: ResponseSender, control: bool) {
        if control {
            self.control_requests.insert(id.clone());
        }
        self.possible_waiters.insert(id.clone());
        self.responses.insert(id, sender);
    }

    pub(super) fn remove(&mut self, id: &RequestId) -> Option<ResponseSender> {
        self.control_requests.remove(id);
        self.possible_waiters.remove(id);
        self.responses.remove(id)
    }

    pub(super) fn has_waiter(&mut self) -> bool {
        // Once a receiver closes it cannot reopen. Remove each canceled ID
        // from the liveness index at most once, without releasing its tombstone.
        while let Some(id) = self.possible_waiters.last() {
            if self
                .responses
                .get(id)
                .is_some_and(|sender| !sender.is_closed())
            {
                return true;
            }
            self.possible_waiters.pop_last();
        }
        false
    }
}
