//! Decides whether progress for a peer's request may still be written after
//! the peer cancelled that request.
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, OnceLock},
};

use tokio_util::sync::CancellationToken;

use super::ServiceError;
use crate::model::{ProgressToken, RequestId};

/// How many cancelled requests are remembered after their handlers finished.
/// Older ones are forgotten first.
const CANCELLED_REQUESTS: usize = 1024;

/// Whether progress for one peer request may still be written.
#[derive(Clone, Default)]
pub(super) struct ProgressGate {
    pub(super) closed: CancellationToken,
    /// The reason the peer gave when it cancelled the request.
    reason: Arc<OnceLock<Option<String>>>,
}

impl ProgressGate {
    /// The result of a progress send that the cancellation stopped.
    pub(super) fn cancelled_error(&self) -> ServiceError {
        ServiceError::Cancelled {
            reason: self.reason.get().cloned().flatten(),
        }
    }
}

/// A peer request that named a progress token.
struct RequestGate {
    token: ProgressToken,
    gate: ProgressGate,
    /// Whether its handler is still running.
    live: bool,
}

/// The progress gates of the peer's requests.
///
/// Progress sent from a request's handler is held by that request's gate.
/// Progress sent from elsewhere (a spawned task, or a retained `Peer`) cannot
/// be traced to its request and is held by the gate of the newest remembered
/// request that named its token. A cancelled request is remembered after its
/// handler finished, because progress for it can still be queued or be sent
/// through a retained `Peer`.
#[derive(Default)]
pub(super) struct InboundProgress {
    by_request: HashMap<RequestId, RequestGate>,
    /// For each token, the requests that named it, oldest first.
    by_token: HashMap<ProgressToken, Vec<RequestId>>,
    /// The cancelled requests whose handlers finished, oldest first.
    cancelled: VecDeque<RequestId>,
}

impl InboundProgress {
    pub(super) fn insert(&mut self, id: RequestId, token: ProgressToken) {
        self.remove(&id);
        // A reused token belongs to the new request, not to finished ones.
        let finished: Vec<RequestId> = self
            .by_token
            .get(&token)
            .into_iter()
            .flatten()
            .filter(|earlier| self.by_request.get(*earlier).is_some_and(|entry| !entry.live))
            .cloned()
            .collect();
        for earlier in &finished {
            self.remove(earlier);
        }
        self.by_token.entry(token.clone()).or_default().push(id.clone());
        self.by_request.insert(
            id,
            RequestGate {
                token,
                gate: ProgressGate::default(),
                live: true,
            },
        );
    }

    /// The gate for progress naming `token`, sent from the handler of `origin`
    /// if there is one.
    pub(super) fn gate(
        &self,
        origin: Option<&RequestId>,
        token: &ProgressToken,
    ) -> Option<&ProgressGate> {
        if let Some(entry) = origin.and_then(|id| self.by_request.get(id))
            && entry.token == *token
        {
            return Some(&entry.gate);
        }
        let newest = self.by_token.get(token)?.last()?;
        self.by_request.get(newest).map(|entry| &entry.gate)
    }

    /// The peer cancelled the request: no more of its progress is written.
    pub(super) fn cancel(&mut self, id: &RequestId, reason: Option<String>) {
        if let Some(entry) = self.by_request.get(id) {
            let _ = entry.gate.reason.set(reason);
            entry.gate.closed.cancel();
        }
    }

    /// The handler of the request finished.
    pub(super) fn finish(&mut self, id: &RequestId) {
        let Some(entry) = self.by_request.get_mut(id).filter(|entry| entry.live) else {
            return;
        };
        if !entry.gate.closed.is_cancelled() {
            self.remove(id);
            return;
        }
        entry.live = false;
        self.cancelled.push_back(id.clone());
        if self.cancelled.len() > CANCELLED_REQUESTS
            && let Some(oldest) = self.cancelled.pop_front()
        {
            self.remove(&oldest);
        }
    }

    fn remove(&mut self, id: &RequestId) {
        let Some(entry) = self.by_request.remove(id) else {
            return;
        };
        if !entry.live {
            self.cancelled.retain(|kept| kept != id);
        }
        if let Some(ids) = self.by_token.get_mut(&entry.token) {
            ids.retain(|earlier| earlier != id);
            if ids.is_empty() {
                self.by_token.remove(&entry.token);
            }
        }
    }
}
